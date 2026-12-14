//! Control-socket server — the main `caucus` process side of the control
//! socket (`docs/design.md` §0 #4, §9).
//!
//! The main process opens this socket alongside the turn-signal socket. A
//! tokio accept task reads one [`ControlCall`] per connection, decodes it into
//! a [`ControlRequest`] and pushes a [`ControlJob`] onto an mpsc channel the
//! [`crate::session::Multiplexer`] event loop drains each tick. The
//! multiplexer executes the request against live panels and answers through
//! the job's oneshot reply channel; this module writes the [`ControlReply`]
//! back on the connection. A call that does not decode is answered here and
//! never reaches the multiplexer.
//!
//! Most requests are answered on the tick they are drained. Two are not:
//! `spawn_role(worktree=true)`, whose `git worktree add` is run off the event
//! loop (`session::runtime::spawn_async`), and `wait` on a busy panel
//! (`session::runtime::wait`). Their oneshot is held and answered on a later
//! tick. The accept task simply awaits the oneshot, so the delay is
//! transparent to this module.
//!
//! `subscribe_events` keeps its connection: the accept task subscribes to the
//! [`EventSubscriber`] *before* queuing the call, so every event after the
//! snapshot the multiplexer answers with is already in its receiver, then
//! streams the events past the snapshot's `seq` until the client closes the
//! connection (or its write side) or falls behind the ring.
//! `subscribe_lane_events` does the same over the process lane bus
//! ([`lane_bus`]), keeping only this session's records; the multiplexer's
//! answer is a plain `ok`, there being no snapshot.
//!
//! A streaming A2A call (`SendStreamingMessage`, `SubscribeToTask`) also
//! subscribes to the event feed before it is queued. The multiplexer answers
//! with the task and the feed `seq` it stands at
//! ([`ControlResponse::TaskStream`]); the task goes out as the reply and
//! then every later change to that task as a `{"id","event":<StreamResponse>}`
//! line, until its terminal status (`docs/design.md` §13.4).
//!
//! Why route through the event loop rather than touch panels here: the
//! `Multiplexer` is `!Send` single-owner state (it owns PTYs, grids). Control
//! requests must execute on the same thread that pumps panels — Invariant
//! I-5's single-owner discipline. The mpsc + oneshot pair is the hand-off.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use super::events::{EVENT_RING, EventSubscriber, PanelEvent};
use super::protocol::{
    ControlCall, ControlEvent, ControlReply, ControlRequest, ControlResponse, ErrorCode,
};
use crate::a2a::model::StreamResponse;
use crate::agent::lane_bus::{self, BUS_CAPACITY, LaneEventRecord};
use crate::line_io::{CappedLine, MAX_IPC_LINE_BYTES, read_capped_line};
use crate::session::id::SessionId;

/// One queued control request plus the channel its [`ControlResponse`] is
/// returned on. The accept task creates these; the multiplexer consumes them.
pub struct ControlJob {
    /// The request to execute against the live multiplexer.
    pub request: ControlRequest,
    /// Oneshot the multiplexer sends the response back on.
    pub reply: oneshot::Sender<ControlResponse>,
    /// Whether that response reached the caller: `true` once its line is
    /// written, `false` (or closed) when the write failed or nothing was
    /// written. Only an answer that counts as a report waits on it.
    pub written: oneshot::Receiver<bool>,
}

/// Errors from the control-socket server.
#[derive(Debug, Error)]
pub enum ControlServerError {
    #[error("control socket io ({path}): {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("control socket {path} is in use by a running caucus")]
    InUse { path: PathBuf },
    #[error("control socket path {path} is a file that is not a socket")]
    NotASocket { path: PathBuf },
}

/// Handle to the running control-socket server.
///
/// The accept loop owns the [`UnixListener`]; the multiplexer drains queued
/// [`ControlJob`]s via [`ControlServer::jobs`].
pub struct ControlServer {
    sock_path: PathBuf,
    rx: mpsc::UnboundedReceiver<ControlJob>,
}

impl ControlServer {
    /// Bind the control socket at `sock_path` and spawn the accept loop;
    /// `subscribe_events` connections subscribe through `events`, and
    /// `subscribe_lane_events` connections receive `session`'s lane events.
    ///
    /// A stale socket file at the path is removed first. The accept loop runs
    /// for the lifetime of the process.
    pub fn bind(
        sock_path: &Path,
        events: EventSubscriber,
        session: SessionId,
    ) -> Result<Self, ControlServerError> {
        clear_stale(sock_path)?;
        let listener = UnixListener::bind(sock_path).map_err(|source| ControlServerError::Io {
            path: sock_path.to_path_buf(),
            source,
        })?;
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(accept_loop(listener, tx, events, session));
        Ok(Self {
            sock_path: sock_path.to_path_buf(),
            rx,
        })
    }

    /// Path the control socket is bound to — injected into the main worker panel's
    /// MCP config as `caucus mcp-serve --control-sock <path>`.
    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    /// Receiver of queued control jobs. The multiplexer drains this each tick
    /// and answers each job through its oneshot reply.
    pub fn jobs(&mut self) -> &mut mpsc::UnboundedReceiver<ControlJob> {
        &mut self.rx
    }

    /// Take jobs from the returned sender instead of the socket, so a test
    /// can queue more calls than it could hold connections open.
    #[cfg(test)]
    pub(crate) fn queue_directly(&mut self) -> mpsc::UnboundedSender<ControlJob> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.rx = rx;
        tx
    }
}

/// Clear what a caucus that exited uncleanly left at `path`, and nothing
/// else: the path can be chosen (`caucus --sock`), so a socket another caucus
/// still answers on, or a file that is not a socket, is refused, not removed.
fn clear_stale(path: &Path) -> Result<(), ControlServerError> {
    use std::os::unix::fs::FileTypeExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    let path = path.to_path_buf();
    if !meta.file_type().is_socket() {
        return Err(ControlServerError::NotASocket { path });
    }
    if std::os::unix::net::UnixStream::connect(&path).is_ok() {
        return Err(ControlServerError::InUse { path });
    }
    std::fs::remove_file(&path).map_err(|source| ControlServerError::Io { path, source })
}

impl Drop for ControlServer {
    /// Remove the bound socket file on shutdown. `bind` only clears a *stale*
    /// file at startup, so without this every `caucus` run left its
    /// `caucus-<id>-ctl.sock` behind in the temp dir — they accumulate by the
    /// hundreds. The accept-loop task is torn down with the tokio runtime at
    /// process exit; unlinking the path here just stops new connects.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

/// Accept connections forever, one task per connection.
async fn accept_loop(
    listener: UnixListener,
    tx: mpsc::UnboundedSender<ControlJob>,
    events: EventSubscriber,
    session: SessionId,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                tokio::spawn(handle_connection(
                    stream,
                    tx.clone(),
                    events.clone(),
                    session,
                ));
            }
            Err(_) => {
                // Transient accept error (e.g. EMFILE): yield and retry.
                tokio::task::yield_now().await;
            }
        }
    }
}

/// Read one call line, queue it as a [`ControlJob`], await the multiplexer's
/// reply, write it back.
///
/// One call, one reply, then the connection closes — the control-socket
/// protocol is not pipelined. A `subscribe_events` reply is followed by its
/// event stream ([`stream_events`]), a `subscribe_lane_events` one by
/// [`stream_lane_events`].
async fn handle_connection(
    stream: UnixStream,
    tx: mpsc::UnboundedSender<ControlJob>,
    events: EventSubscriber,
    session: SessionId,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // Bounded read: a peer cannot OOM the listener with a newline-less flood
    // (`line_io`). Over-cap calls are answered with an error, not buffered.
    let mut line = String::new();
    let (id, request) = match read_capped_line(&mut reader, &mut line, MAX_IPC_LINE_BYTES).await {
        Ok(CappedLine::Eof) => return, // client closed without sending
        Ok(CappedLine::Line) => match decode(line.trim_end()) {
            Ok(call) => call,
            Err(reply) => {
                send_line(&mut write_half, &reply).await;
                return;
            }
        },
        Ok(CappedLine::TooLong) => {
            let reply = ControlReply::error(
                None,
                ErrorCode::InvalidRequest,
                format!("control call exceeds {MAX_IPC_LINE_BYTES} bytes"),
            );
            send_line(&mut write_half, &reply).await;
            return;
        }
        Err(err) => {
            warn!(error = %err, "control socket read failed");
            return;
        }
    };

    // Subscribe before the call is queued, so no event published between
    // the snapshot and this task reading the reply is missed.
    let receiver = matches!(request, ControlRequest::SubscribeEvents).then(|| events.subscribe());
    let task_receiver = request.streams_task().then(|| events.subscribe());
    let lane_receiver =
        matches!(request, ControlRequest::SubscribeLaneEvents).then(lane_bus::subscribe);
    let (written, written_rx) = oneshot::channel();
    let response = match execute(request, written_rx, &tx).await {
        Ok(response) => response,
        Err((code, message)) => {
            send_line(
                &mut write_half,
                &ControlReply::error(Some(id), code, message),
            )
            .await;
            return;
        }
    };
    let stream_from = match (&response, receiver) {
        (ControlResponse::Subscribed { seq, .. }, Some(receiver)) => Some((*seq, receiver)),
        _ => None,
    };
    let lane_from = match (&response, lane_receiver) {
        (ControlResponse::Ok, Some(receiver)) => Some(receiver),
        _ => None,
    };
    let task_from = match (&response, task_receiver) {
        (ControlResponse::TaskStream { after, task, .. }, Some(receiver)) => {
            Some((*after, task.clone(), receiver))
        }
        _ => None,
    };
    let sent = send_line(
        &mut write_half,
        &ControlReply::response(Some(id.clone()), response),
    )
    .await;
    let _ = written.send(sent);
    if let (true, Some((seq, receiver))) = (sent, stream_from) {
        stream_events(&id, seq, receiver, reader, &mut write_half).await;
    } else if let (true, Some(receiver)) = (sent, lane_from) {
        stream_lane_events(&id, session, receiver, reader, &mut write_half).await;
    } else if let (true, Some((after, task, receiver))) = (sent, task_from) {
        stream_task(&id, after, &task, receiver, reader, &mut write_half).await;
    }
}

/// Decode `line` into its id and request, or the reply rejecting it.
fn decode(line: &str) -> Result<(String, ControlRequest), ControlReply> {
    let call = serde_json::from_str::<ControlCall>(line).map_err(|err| {
        ControlReply::error(
            salvage_id(line),
            ErrorCode::InvalidRequest,
            format!("malformed control call: {err}"),
        )
    })?;
    match ControlRequest::from_control_call(&call) {
        Ok(request) => Ok((call.id, request)),
        Err(err) => Err(ControlReply::error(Some(call.id), err.code, err.message)),
    }
}

/// Run `request` through the multiplexer and await its response.
async fn execute(
    request: ControlRequest,
    written: oneshot::Receiver<bool>,
    tx: &mpsc::UnboundedSender<ControlJob>,
) -> Result<ControlResponse, (ErrorCode, &'static str)> {
    let (reply_tx, reply_rx) = oneshot::channel();
    let job = ControlJob {
        request,
        reply: reply_tx,
        written,
    };
    if tx.send(job).is_err() {
        return Err((
            ErrorCode::Unavailable,
            "caucus multiplexer is shutting down",
        ));
    }
    // A dropped reply channel means the multiplexer is gone.
    reply_rx.await.map_err(|_| {
        (
            ErrorCode::Unavailable,
            "caucus multiplexer dropped the request",
        )
    })
}

/// Write each event after `after` as a [`ControlEvent`] line until the
/// client closes the connection or its write side, a write fails, or the
/// subscriber lags past the ring — which is answered with
/// [`ErrorCode::EventsLost`]. Bytes the client sends meanwhile are ignored.
async fn stream_events(
    id: &str,
    after: u64,
    mut events: broadcast::Receiver<PanelEvent>,
    mut reader: impl AsyncRead + Unpin,
    write_half: &mut (impl AsyncWrite + Unpin),
) {
    let mut discard = [0u8; 512];
    loop {
        tokio::select! {
            event = events.recv() => match event {
                // Already in the snapshot.
                Ok(event) if event.seq() <= after => {}
                Ok(event) => {
                    let line = ControlEvent { id: id.to_string(), event };
                    if !send_line(write_half, &line).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    let reply = ControlReply::error(
                        Some(id.to_string()),
                        ErrorCode::EventsLost,
                        format!(
                            "subscriber fell {missed} events behind the {EVENT_RING}-event \
                             ring; subscribe again"
                        ),
                    );
                    send_line(write_half, &reply).await;
                    return;
                }
                Err(RecvError::Closed) => return,
            },
            read = reader.read(&mut discard) => {
                if matches!(read, Ok(0) | Err(_)) {
                    return;
                }
            }
        }
    }
}

/// Write each lane event `session` persists as a [`ControlEvent`] line, on
/// the same terms as [`stream_events`]: until the client closes, a write
/// fails, or the subscriber lags past [`BUS_CAPACITY`] — answered with
/// [`ErrorCode::EventsLost`], since a gap in an audit stream must not pass
/// silently. Another session's records (the bus is process-wide) are skipped.
async fn stream_lane_events(
    id: &str,
    session: SessionId,
    mut events: broadcast::Receiver<LaneEventRecord>,
    mut reader: impl AsyncRead + Unpin,
    write_half: &mut (impl AsyncWrite + Unpin),
) {
    let mut discard = [0u8; 512];
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) if event.session_id != session => {}
                Ok(event) => {
                    let line = ControlEvent { id: id.to_string(), event };
                    if !send_line(write_half, &line).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    let reply = ControlReply::error(
                        Some(id.to_string()),
                        ErrorCode::EventsLost,
                        format!(
                            "subscriber fell {missed} lane events behind the \
                             {BUS_CAPACITY}-event bus; subscribe again and backfill \
                             from the agent manifests by index"
                        ),
                    );
                    send_line(write_half, &reply).await;
                    return;
                }
                Err(RecvError::Closed) => return,
            },
            read = reader.read(&mut discard) => {
                if matches!(read, Ok(0) | Err(_)) {
                    return;
                }
            }
        }
    }
}

/// Write each change to `task` published after event `after` as a
/// [`ControlEvent`] line carrying the A2A [`StreamResponse`], and close after
/// the terminal status update. Ends otherwise as [`stream_events`] does:
/// the client closes, a write fails, or the subscriber lags past the ring
/// ([`ErrorCode::EventsLost`]).
async fn stream_task(
    id: &str,
    after: u64,
    task: &str,
    mut events: broadcast::Receiver<PanelEvent>,
    mut reader: impl AsyncRead + Unpin,
    write_half: &mut (impl AsyncWrite + Unpin),
) {
    let mut discard = [0u8; 512];
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(PanelEvent::Task { seq, update, .. })
                    if seq > after && update.task_id() == Some(task) =>
                {
                    let last = matches!(&*update, StreamResponse::StatusUpdate(u)
                        if u.status.state.is_terminal());
                    let line = ControlEvent { id: id.to_string(), event: *update };
                    if !send_line(write_half, &line).await || last {
                        return;
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(missed)) => {
                    let reply = ControlReply::error(
                        Some(id.to_string()),
                        ErrorCode::EventsLost,
                        format!(
                            "subscriber fell {missed} events behind the {EVENT_RING}-event \
                             ring; read the task with GetTask and subscribe again"
                        ),
                    );
                    send_line(write_half, &reply).await;
                    return;
                }
                Err(RecvError::Closed) => return,
            },
            read = reader.read(&mut discard) => {
                if matches!(read, Ok(0) | Err(_)) {
                    return;
                }
            }
        }
    }
}

/// The string `id` of a line that is JSON but not a valid call, so the
/// caller can still match the error to its request.
fn salvage_id(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    value.get("id")?.as_str().map(str::to_string)
}

/// Serialise `line` and write it newline-terminated. Logs a serialise or
/// write error and returns `false`; the caller then closes the connection.
async fn send_line(write_half: &mut (impl AsyncWrite + Unpin), line: &impl Serialize) -> bool {
    let mut out = match serde_json::to_string(line) {
        Ok(out) => out,
        Err(err) => {
            warn!(error = %err, "control reply serialise failed");
            return false;
        }
    };
    out.push('\n');
    if let Err(err) = write_half.write_all(out.as_bytes()).await {
        warn!(error = %err, "control socket write failed");
        return false;
    }
    write_half.flush().await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::control_client::call;
    use crate::mcp::events::{EventFeed, test_row};
    use crate::session::id::PanelId;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, Lines};
    use tokio::net::unix::OwnedReadHalf;

    /// Dropping the server removes its socket file, so it does not accumulate
    /// in the temp dir across runs.
    #[tokio::test]
    async fn drop_removes_the_socket_file() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        {
            let _server =
                ControlServer::bind(&sock, EventFeed::new().subscriber(), SessionId::new())
                    .unwrap();
            assert!(sock.exists(), "bind creates the socket");
        }
        assert!(!sock.exists(), "drop removes the socket");
    }

    /// Binding clears a socket left by a caucus gone uncleanly, but refuses
    /// one a running caucus answers on, and a file that is not a socket.
    #[tokio::test]
    async fn bind_clears_only_a_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let bind = |path: &Path| {
            ControlServer::bind(path, EventFeed::new().subscriber(), SessionId::new())
        };
        let sock = dir.path().join("control.sock");
        let stale = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        drop(stale);
        let live = bind(&sock).expect("a stale socket is cleared");
        assert!(matches!(bind(&sock), Err(ControlServerError::InUse { .. })));
        assert!(sock.exists(), "the live socket is kept");
        drop(live);

        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "keep").unwrap();
        assert!(matches!(
            bind(&file),
            Err(ControlServerError::NotASocket { .. })
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    /// A call written to the socket reaches the job channel decoded, and a
    /// reply sent on the job's oneshot makes it back to the client.
    #[tokio::test]
    async fn call_round_trips_through_job_channel() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let mut server =
            ControlServer::bind(&sock, EventFeed::new().subscriber(), SessionId::new()).unwrap();

        let panel = PanelId::new();
        let client_sock = sock.clone();
        let client = tokio::spawn(async move {
            call(
                &client_sock,
                "t1",
                "ctrl_c",
                &serde_json::json!({"panel": panel.to_string()}),
            )
            .await
            .unwrap()
        });

        // Act as the multiplexer: drain one job and answer it.
        let job = server.jobs().recv().await.expect("job queued");
        assert_eq!(job.request, ControlRequest::CtrlC { panel });
        job.reply.send(ControlResponse::Ok).unwrap();

        assert_eq!(client.await.unwrap(), Ok(ControlResponse::Ok));
    }

    /// A job learns whether its reply reached the caller: written while the
    /// caller is connected, not written once it has gone.
    #[tokio::test]
    async fn a_job_learns_whether_its_reply_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let mut server =
            ControlServer::bind(&sock, EventFeed::new().subscriber(), SessionId::new()).unwrap();
        let line = |id: &str| {
            format!(
                "{{\"id\":\"{id}\",\"method\":\"ctrl_c\",\"params\":{{\"panel\":\"{}\"}}}}\n",
                PanelId::new()
            )
        };

        let mut present = UnixStream::connect(&sock).await.unwrap();
        present.write_all(line("t1").as_bytes()).await.unwrap();
        let job = server.jobs().recv().await.expect("job queued");
        job.reply.send(ControlResponse::Ok).unwrap();
        assert_eq!(job.written.await, Ok(true));

        let mut gone = UnixStream::connect(&sock).await.unwrap();
        gone.write_all(line("t2").as_bytes()).await.unwrap();
        let job = server.jobs().recv().await.expect("job queued");
        drop(gone);
        job.reply.send(ControlResponse::Ok).unwrap();
        assert_eq!(job.written.await, Ok(false));
        drop(present);
    }

    /// Write `line` raw and parse the one reply line.
    async fn raw_exchange(sock: &Path, line: &[u8]) -> ControlReply {
        let mut stream = UnixStream::connect(sock).await.unwrap();
        stream.write_all(line).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut reply = String::new();
        reader.read_line(&mut reply).await.unwrap();
        serde_json::from_str(reply.trim_end()).unwrap()
    }

    /// A line that is not a call, or names an unknown method, is answered
    /// `invalid_request` and never reaches the job channel. The id is echoed
    /// whenever the line carried one.
    #[tokio::test]
    async fn an_invalid_call_is_rejected_without_a_job() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let mut server =
            ControlServer::bind(&sock, EventFeed::new().subscriber(), SessionId::new()).unwrap();

        let reply = raw_exchange(&sock, b"this is not json\n").await;
        assert_eq!(reply.id, None);
        assert_eq!(
            reply.into_result().unwrap_err().code,
            ErrorCode::InvalidRequest
        );

        let reply = raw_exchange(&sock, b"{\"id\":\"q\",\"method\":\"nope\"}\n").await;
        assert_eq!(reply.id.as_deref(), Some("q"));
        let error = reply.into_result().unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.message.contains("unknown method `nope`"));

        let reply = raw_exchange(&sock, b"{\"id\":\"q\",\"op\":\"list_panels\"}\n").await;
        assert_eq!(reply.id.as_deref(), Some("q"));
        assert_eq!(
            reply.into_result().unwrap_err().code,
            ErrorCode::InvalidRequest
        );

        assert!(server.jobs().try_recv().is_err());
    }

    /// Connect, send a `subscribe_events` call, and wait until the server
    /// has subscribed and queued it.
    async fn subscribe(
        sock: &Path,
        server: &mut ControlServer,
    ) -> (
        Lines<BufReader<OwnedReadHalf>>,
        tokio::net::unix::OwnedWriteHalf,
        ControlJob,
    ) {
        let (read_half, mut write_half) = UnixStream::connect(sock).await.unwrap().into_split();
        write_half
            .write_all(b"{\"id\":\"s\",\"method\":\"subscribe_events\"}\n")
            .await
            .unwrap();
        let job = server.jobs().recv().await.expect("job queued");
        assert_eq!(job.request, ControlRequest::SubscribeEvents);
        (BufReader::new(read_half).lines(), write_half, job)
    }

    async fn next_json(lines: &mut Lines<BufReader<OwnedReadHalf>>) -> Value {
        let line = lines.next_line().await.unwrap().expect("a line");
        serde_json::from_str(&line).unwrap()
    }

    /// The snapshot reply is followed by exactly the events after its seq,
    /// gap-free: an event published after the server subscribed but before
    /// the snapshot was taken is already in the snapshot and is not resent.
    /// Closing the client's write side ends the stream.
    #[tokio::test]
    async fn a_subscription_streams_the_events_after_its_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let mut feed = EventFeed::new();
        let mut server = ControlServer::bind(&sock, feed.subscriber(), SessionId::new()).unwrap();
        let a = PanelId::new();
        feed.publish(vec![test_row(a, "idle")]);

        let (mut lines, write_half, job) = subscribe(&sock, &mut server).await;
        feed.publish(vec![test_row(a, "working")]);
        let (seq, panels) = feed.snapshot();
        assert_eq!(seq, 2);
        job.reply
            .send(ControlResponse::Subscribed {
                session_id: SessionId::new(),
                seq,
                panels,
            })
            .unwrap();
        feed.publish(vec![test_row(a, "idle")]);
        feed.publish(vec![]);

        let reply = next_json(&mut lines).await;
        assert_eq!(reply["id"], "s");
        assert_eq!(reply["result"]["type"], "subscribed");
        assert_eq!(reply["result"]["seq"], 2);
        assert_eq!(reply["result"]["panels"][0]["state"], "working");
        let first = next_json(&mut lines).await;
        let second = next_json(&mut lines).await;
        assert_eq!(first["id"], "s");
        assert_eq!(
            [&first["event"]["seq"], &second["event"]["seq"]],
            [&json!(3), &json!(4)]
        );
        assert_eq!(first["event"]["type"], "panel_updated");
        assert_eq!(first["event"]["panel"]["state"], "idle");
        assert_eq!(
            second["event"],
            json!({"type": "panel_removed", "seq": 4, "panel_id": a.to_string()})
        );

        drop(write_half);
        assert_eq!(lines.next_line().await.unwrap(), None);
    }

    /// A subscriber more than the ring behind gets one `events_lost` error
    /// and the connection closes.
    #[tokio::test]
    async fn a_subscriber_past_the_ring_gets_events_lost() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let mut feed = EventFeed::new();
        let mut server = ControlServer::bind(&sock, feed.subscriber(), SessionId::new()).unwrap();
        let a = PanelId::new();

        let (mut lines, _write_half, job) = subscribe(&sock, &mut server).await;
        let (seq, panels) = feed.snapshot();
        job.reply
            .send(ControlResponse::Subscribed {
                session_id: SessionId::new(),
                seq,
                panels,
            })
            .unwrap();
        // No await: the connection task cannot drain while the ring overflows.
        for i in 0..=EVENT_RING {
            feed.publish(vec![test_row(
                a,
                if i % 2 == 0 { "idle" } else { "working" },
            )]);
        }

        assert_eq!(next_json(&mut lines).await["result"]["type"], "subscribed");
        let lost = next_json(&mut lines).await;
        assert_eq!(lost["id"], "s");
        assert_eq!(lost["error"]["code"], "events_lost");
        assert_eq!(lines.next_line().await.unwrap(), None);
    }

    /// A task stream sends the task as its reply, then only that task's
    /// changes after the answer's `seq`, and closes after the terminal
    /// status update.
    #[tokio::test]
    async fn a_task_stream_follows_one_task_to_its_end() {
        use crate::a2a::model::{
            Message, Part, Role, TaskState, TaskStatus, TaskStatusUpdateEvent,
        };
        use crate::a2a::store::Actor;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let mut feed = EventFeed::new();
        let mut server = ControlServer::bind(&sock, feed.subscriber(), SessionId::new()).unwrap();
        let tenant = PanelId::new();
        let status = |task: &str, state| {
            StreamResponse::StatusUpdate(Box::new(TaskStatusUpdateEvent {
                task_id: task.into(),
                context_id: "c".into(),
                status: TaskStatus {
                    state,
                    message: None,
                    timestamp: chrono::Utc::now(),
                },
            }))
        };
        let message = StreamResponse::Message(Box::new(Message {
            message_id: "m".into(),
            context_id: Some("c".into()),
            task_id: Some("t1".into()),
            role: Role::User,
            parts: vec![Part::text("more")],
            metadata: None,
            extensions: Vec::new(),
            reference_task_ids: Vec::new(),
        }));

        let (read_half, mut write) = UnixStream::connect(&sock).await.unwrap().into_split();
        let mut lines = BufReader::new(read_half).lines();
        write
            .write_all(
                b"{\"id\":\"w\",\"method\":\"SubscribeToTask\",\"serviceParams\":{\"A2A-Version\":\"1.0\"},\"params\":{\"id\":\"t1\"}}\n",
            )
            .await
            .unwrap();
        let job = server.jobs().recv().await.expect("job queued");
        assert!(job.request.streams_task());
        // Before the answer: already in the task the reply carries.
        feed.publish_task(tenant, Actor::Caucus, &[status("t1", TaskState::Working)]);
        job.reply
            .send(ControlResponse::TaskStream {
                after: feed.seq(),
                task: "t1".into(),
                first: json!({"task": {"id": "t1"}}),
            })
            .unwrap();
        feed.publish_task(tenant, Actor::User, &[message]);
        feed.publish_task(tenant, Actor::User, &[status("t2", TaskState::Completed)]);
        feed.publish_task(tenant, Actor::User, &[status("t1", TaskState::Completed)]);
        feed.publish_task(tenant, Actor::User, &[status("t1", TaskState::Working)]);

        let reply = next_json(&mut lines).await;
        assert_eq!(
            reply["result"],
            json!({"type": "a2a", "response": {"task": {"id": "t1"}}})
        );
        let first = next_json(&mut lines).await;
        assert_eq!(first["id"], "w");
        assert_eq!(first["event"]["message"]["messageId"], "m");
        let last = next_json(&mut lines).await;
        assert_eq!(last["event"]["statusUpdate"]["taskId"], "t1");
        assert_eq!(
            last["event"]["statusUpdate"]["status"]["state"],
            "TASK_STATE_COMPLETED"
        );
        assert_eq!(
            lines.next_line().await.unwrap(),
            None,
            "closed after the end"
        );
    }

    /// Connect, send a `subscribe_lane_events` call, wait until it is queued
    /// (so the server holds a lane-bus receiver), and answer it `ok`.
    async fn subscribe_lanes(
        sock: &Path,
        server: &mut ControlServer,
    ) -> (
        Lines<BufReader<OwnedReadHalf>>,
        tokio::net::unix::OwnedWriteHalf,
    ) {
        let (read_half, mut write_half) = UnixStream::connect(sock).await.unwrap().into_split();
        write_half
            .write_all(b"{\"id\":\"l\",\"method\":\"subscribe_lane_events\"}\n")
            .await
            .unwrap();
        let job = server.jobs().recv().await.expect("job queued");
        assert_eq!(job.request, ControlRequest::SubscribeLaneEvents);
        job.reply.send(ControlResponse::Ok).unwrap();
        (BufReader::new(read_half).lines(), write_half)
    }

    fn fresh_manifest(session: SessionId) -> crate::agent::AgentManifest {
        crate::agent::AgentManifest::new(
            session,
            PanelId::new(),
            "worker",
            "worker-1",
            crate::role::spec::AgentCli::Claude,
            None,
        )
    }

    /// The `ok` reply is followed by this session's persisted lane events in
    /// timeline order, each with its index, and a `turn_completed` carries
    /// the transcript path. Another session's event, persisted first, never
    /// appears. Closing the client's write side ends the stream.
    #[tokio::test]
    async fn a_lane_subscription_streams_this_sessions_persisted_events() {
        use crate::agent::manifest;
        use crate::signal::{TurnKind, TurnSignal};

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let session = SessionId::new();
        let mut server =
            ControlServer::bind(&sock, EventFeed::new().subscriber(), session).unwrap();
        let (mut lines, write_half) = subscribe_lanes(&sock, &mut server).await;

        let mut other = fresh_manifest(SessionId::new());
        manifest::write(&mut other, dir.path(), None).unwrap();
        let mut ours = fresh_manifest(session);
        manifest::write(&mut ours, dir.path(), None).unwrap();
        let signal = TurnSignal::now(
            session,
            ours.panel_id,
            TurnKind::Stop,
            None,
            json!({ "transcript_path": "/tmp/t.jsonl" }),
        );
        manifest::record_turn_completed(&mut ours, dir.path(), &signal, true).unwrap();

        let reply = next_json(&mut lines).await;
        assert_eq!(reply, json!({"id": "l", "result": {"type": "ok"}}));
        let started = next_json(&mut lines).await;
        assert_eq!(started["id"], "l");
        assert_eq!(started["event"]["agent_id"], ours.agent_id.to_string());
        assert_eq!(started["event"]["index"], 0);
        assert_eq!(started["event"]["lane_event"]["kind"]["kind"], "started");
        assert_eq!(started["event"]["transcript_path"], Value::Null);
        let turn = next_json(&mut lines).await;
        assert_eq!(turn["event"]["index"], 1);
        assert_eq!(
            turn["event"]["lane_event"]["kind"]["kind"],
            "turn_completed"
        );
        assert_eq!(turn["event"]["transcript_path"], "/tmp/t.jsonl");

        drop(write_half);
        assert_eq!(lines.next_line().await.unwrap(), None);
    }

    /// A lane subscriber more than the bus behind gets one `events_lost`
    /// error and the connection closes.
    #[tokio::test]
    async fn a_lane_subscriber_past_the_bus_gets_events_lost() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let session = SessionId::new();
        let mut server =
            ControlServer::bind(&sock, EventFeed::new().subscriber(), session).unwrap();
        let (mut lines, _write_half) = subscribe_lanes(&sock, &mut server).await;

        // No await: the connection task cannot drain while the bus overflows.
        for _ in 0..=BUS_CAPACITY {
            let mut m = fresh_manifest(session);
            crate::agent::manifest::write(&mut m, dir.path(), None).unwrap();
        }

        assert_eq!(next_json(&mut lines).await["result"]["type"], "ok");
        let lost = next_json(&mut lines).await;
        assert_eq!(lost["id"], "l");
        assert_eq!(lost["error"]["code"], "events_lost");
        assert_eq!(lines.next_line().await.unwrap(), None);
    }
}
