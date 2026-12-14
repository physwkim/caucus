//! PTY layer: a thin wrapper over `portable-pty` — one PTY per panel.
//! See `docs/design.md` §0 #3, §9.
//!
//! A panel holds a [`Pty`], which is either a [`LocalPty`] on this machine or
//! a [`RemotePty`](crate::host::RemotePty) whose [`LocalPty`] lives in a
//! sub-host's `caucus host serve` daemon. Both answer the same calls, so the
//! panel, grid and capture code never branch on where the agent runs.
//!
//! **Invariant I-5** (`docs/design.md` §12): PTYs are created and destroyed
//! only by `LocalPty::spawn` / `LocalPty::kill`, on whichever host runs them.
//! No module calls `openpty`/`fork` directly.
//!
//! Layout: `LocalPty::spawn` opens a PTY pair, spawns the child on the slave,
//! drops the slave, and starts two threads: a *reader* thread draining the
//! master reader into an `mpsc` channel, and a *writer* thread draining a
//! second `mpsc` channel into the master writer. `read` non-blockingly
//! drains the reader channel; `write` non-blockingly *enqueues* onto the
//! writer channel (`docs/design.md` §0 #11, the fully bidirectional input
//! path); `kill` kills the child and joins both threads so no fd or
//! thread leaks.
//!
//! The writer thread exists so the blocking `write_all` to the PTY master
//! happens off the caucus event-loop thread. An agent that has stopped reading
//! its stdin (busy, hung, suspended) fills the kernel PTY input buffer; a
//! synchronous `write_all` from the event loop would then block the entire
//! multiplexer — no input, no pump, no redraw. With the writer thread, that
//! block lands harmlessly in the per-panel writer thread while the event loop
//! keeps ticking. The queue feeding that thread is bounded, so a child that
//! never resumes reading eventually makes `write` report `WriterFull` instead
//! of growing memory without limit.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use thiserror::Error;

/// `TERM` presented to panel children. A panel's terminal is caucus's own
/// grid ([`crate::term::grid`]) — a vte-driven emulator of the xterm-256color
/// repertoire (true-colour SGR is accepted but approximated to the 256
/// palette) — never the terminal caucus itself runs in. Advertising the outer
/// terminal instead makes agents adapt to a terminal they cannot see: a
/// tmux-hosted caucus leaks `TERM=tmux-256color` and the agent downgrades
/// colours and drops synchronized-output framing.
const PANEL_TERM: &str = "xterm-256color";

/// Outer-terminal identity and control-channel variables scrubbed from panel
/// children. Identity vars (`COLORTERM`, `TERM_PROGRAM`,
/// `TERM_PROGRAM_VERSION`) describe the terminal caucus runs in, not the
/// panel's grid. `TMUX`/`TMUX_PANE`/`WEZTERM_PANE`/`WEZTERM_UNIX_SOCKET`/
/// `ITERM_SESSION_ID` are live control handles — leaked into a panel, an
/// agent shelling out to `tmux`/`wezterm cli` would act on the *host*
/// session, not anything of its own.
const OUTER_TERMINAL_VARS: &[&str] = &[
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TMUX",
    "TMUX_PANE",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "ITERM_SESSION_ID",
];

/// Set by Claude Code, in everything it starts, to its own pid: a claude
/// born with it was started by another claude, and its signals are not its
/// panel's (`docs/design.md` §7.10). A panel's own agent must start without
/// it, even when a claude started caucus.
const OUTER_AGENT_VARS: &[&str] = &["CLAUDE_PID"];

/// How to launch the child process inside a PTY.
#[derive(Debug, Clone)]
pub struct PtyCommand {
    /// Program to exec (e.g. `claude`, `codex`).
    pub program: OsString,
    /// Arguments.
    pub args: Vec<OsString>,
    /// Working directory — the panel's worktree, when execute-phase.
    pub cwd: Option<PathBuf>,
    /// Extra environment to inject — the `CAUCUS_*` vars (`docs/design.md`
    /// §7.1) go here.
    pub env: HashMap<String, String>,
}

impl PtyCommand {
    /// A command launching `program` with no args.
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: HashMap::new(),
        }
    }

    /// Translate into a `portable-pty` [`CommandBuilder`].
    fn to_builder(&self) -> CommandBuilder {
        let mut builder = CommandBuilder::new(&self.program);
        builder.args(&self.args);
        if let Some(cwd) = &self.cwd {
            builder.cwd(cwd);
        }
        // The child inherits the caucus process environment by default, but
        // its terminal is caucus's grid, not the terminal (or tmux) caucus
        // runs in — so the outer terminal's identity is replaced with the
        // grid's ([`PANEL_TERM`], [`OUTER_TERMINAL_VARS`]). This keeps a
        // panel's environment identical whether caucus runs bare or inside
        // tmux.
        builder.env("TERM", PANEL_TERM);
        for var in OUTER_TERMINAL_VARS.iter().chain(OUTER_AGENT_VARS) {
            builder.env_remove(var);
        }
        // These entries (the `CAUCUS_*` vars, §7.1) are layered on last, so
        // an explicit entry wins over the defaults above.
        for (key, value) in &self.env {
            builder.env(key, value);
        }
        builder
    }
}

/// Errors from PTY operations.
#[derive(Debug, Error)]
pub enum PtyError {
    #[error("pty open: {0}")]
    Open(String),
    #[error("pty spawn: {0}")]
    Spawn(String),
    #[error("pty io: {0}")]
    Io(#[from] std::io::Error),
    #[error("pty writer closed")]
    WriterClosed,
    /// The writer queue is full: the child has stopped draining its stdin and
    /// the bounded queue has filled. Transient — the input was not accepted and
    /// the caller may retry once the child reads again. Distinct from
    /// [`PtyError::WriterClosed`], which means the panel is dead.
    #[error("pty writer full")]
    WriterFull,
}

/// When the writes that hold a `\r` began and ended reaching a PTY, on this
/// machine's monotonic clock ([`crate::signal::mono_ns`]): the machine a
/// panel runs on tells by them whether a hook fired after an Enter,
/// comparing times only of its own.
#[derive(Debug, Default)]
pub(crate) struct EnterLog {
    /// The latest such writes, oldest first.
    recent: VecDeque<Enter>,
    /// The newest one `recent` let go.
    dropped: Option<Enter>,
}

/// One write holding a `\r`.
#[derive(Debug, Clone, Copy)]
struct Enter {
    /// The input offset past it.
    end: u64,
    /// When it began.
    began: u64,
    /// When it ended; `None` while it runs.
    written: Option<u64>,
}

/// Which time of an Enter a hook is measured against ([`EnterLog::before`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnterEdge {
    /// Its write began: for the hook a local command ends with, which the
    /// command's own Enter may set off before its write returns.
    Begun,
    /// Its write ended: for any other hook, so one that fired while the
    /// Enter was being written is not taken as after it.
    Written,
}

impl EnterLog {
    const KEPT: usize = 64;

    fn begin(&mut self, end: u64, at: u64) {
        if self.recent.len() == Self::KEPT {
            self.dropped = self.recent.pop_front();
        }
        self.recent.push_back(Enter {
            end,
            began: at,
            written: None,
        });
    }

    fn written(&mut self, end: u64, at: u64) {
        if let Some(enter) = self.recent.back_mut().filter(|e| e.end == end) {
            enter.written = Some(at);
        }
    }

    /// The input offset past the last Enter whose `edge` came before
    /// `fired`: `0` when none did, `None` when that is older than the log
    /// keeps.
    pub(crate) fn before(&self, fired: u64, edge: EnterEdge) -> Option<u64> {
        let at = |e: &Enter| match edge {
            EnterEdge::Begun => Some(e.began),
            EnterEdge::Written => e.written,
        };
        let last = self.recent.iter().rev().chain(&self.dropped);
        match last
            .into_iter()
            .find(|e| at(e).is_some_and(|at| at < fired))
        {
            Some(e) => Some(e.end),
            None => self.dropped.is_none().then_some(0),
        }
    }
}

/// One pseudo-terminal owning a child agent process (`docs/design.md` §9.1,
/// Invariant I-5).
pub struct LocalPty {
    size: PtySize,
    /// Master side of the PTY pair. Owns the master fd; used for `resize`.
    /// `None` after `kill` drops it. Held as an `Option` so `kill` can close it
    /// while the `Pty` lives on: dropping the *last* master-side reference (this
    /// handle plus the reader's and writer's cloned fds) closes the master
    /// device, which makes a child wedged in a PTY write fail with `EIO` and
    /// exit — macOS does not interrupt a flow-controlled PTY write even with
    /// `SIGKILL`, so this is what lets `kill` reap such a child instead of
    /// leaving it wedged until the `Pty` is finally dropped.
    master: Option<Box<dyn MasterPty + Send>>,
    /// The child agent process. `kill` tears it down.
    child: Box<dyn Child + Send + Sync>,
    /// Sender to the writer thread (`docs/design.md` §0 #11). `write` enqueues
    /// bytes here non-blockingly; the writer thread performs the blocking
    /// `write_all` to the master off the event loop. Bounded (a `SyncSender`)
    /// so a child that stops draining its stdin cannot grow this queue without
    /// limit; `write` `try_send`s and reports [`PtyError::WriterFull`] rather
    /// than blocking the event loop when it is full. `None` after `kill` (the
    /// drop ends the writer thread). Each chunk goes with the input offset
    /// past it.
    writer_tx: Option<SyncSender<(Vec<u8>, u64)>>,
    /// The input offset past the last byte queued, counted from the spawn.
    input_end: u64,
    /// The Enters the writer thread writes, as it begins and ends each.
    enters: Arc<Mutex<EnterLog>>,
    /// Receiving end of the reader thread's channel; `read` drains it.
    /// `None` after `kill` drops it: dropping the receiver makes a reader thread
    /// parked in `send` on a full channel observe `Err` and exit, so the join in
    /// `kill` cannot hang the event loop.
    rx: Option<Receiver<Vec<u8>>>,
    /// Join handle for the reader thread; `kill` joins it.
    reader: Option<JoinHandle<()>>,
    /// Join handle for the writer thread; `kill` joins it.
    writer: Option<JoinHandle<()>>,
    /// When [`hang_up`](Self::hang_up) sent the child `SIGHUP`.
    hung_up_at: Option<Instant>,
}

impl LocalPty {
    /// Max chunks buffered between the reader thread and the event loop before
    /// back-pressure kicks in. The event loop drains the whole queue every tick
    /// (~4 ms), so this only fills when the loop stalls; at 8 KiB/chunk it caps
    /// the per-panel read buffer at ~8 MiB instead of letting it grow without
    /// bound when a panel firehoses output.
    const READER_CHANNEL_BOUND: usize = 1024;

    /// Max input chunks buffered between the event loop and the writer thread
    /// before [`write`](Self::write) starts reporting [`PtyError::WriterFull`].
    /// Unlike the reader's producer (the child, throttled by kernel PTY
    /// back-pressure), this queue's producer is the event loop, which must never
    /// block — so a full queue is reported, not waited on. The cap matters only
    /// when a child stops draining its stdin: without it, every keystroke or
    /// `send_keys` while the child is wedged would accumulate without limit.
    const WRITER_CHANNEL_BOUND: usize = 1024;

    /// How long `kill` lets the child exit on its own after `SIGHUP`. Claude
    /// Code needs about 0.6 s to finish its exit handler; only a child that
    /// ignores `SIGHUP` waits this out.
    const HANGUP_GRACE: Duration = Duration::from_secs(3);

    /// Spawn `command` inside a fresh PTY sized `cols x rows`.
    ///
    /// Single owner of PTY creation (Invariant I-5).
    pub(crate) fn spawn(command: &PtyCommand, cols: u16, rows: u16) -> Result<Self, PtyError> {
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };

        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| PtyError::Open(e.to_string()))?;

        let child = pair
            .slave
            .spawn_command(command.to_builder())
            .map_err(|e| PtyError::Spawn(e.to_string()))?;
        // The slave fd is no longer needed once the child holds it; dropping
        // it lets the reader see EOF when the child exits.
        drop(pair.slave);

        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Open(e.to_string()))?;

        let mut master_reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::Open(e.to_string()))?;

        // Bounded so a panel firehosing output while the event loop is busy
        // cannot grow this queue without limit. A full channel blocks the
        // reader thread's `send`, which stops draining the PTY master — kernel
        // back-pressure then stalls the child's writes until the event loop
        // drains a tick later. Memory is capped at
        // `READER_CHANNEL_BOUND × 8 KiB` per panel instead of unbounded.
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(Self::READER_CHANNEL_BOUND);
        let reader = std::thread::Builder::new()
            .name("caucus-pty-reader".to_string())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match master_reader.read(&mut buf) {
                        // EOF: child closed the PTY. Stop the thread.
                        Ok(0) => break,
                        Ok(n) => {
                            // Blocks when the queue is full (consumer behind);
                            // an Err means the receiver dropped (Pty gone).
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(PtyError::Io)?;

        // Writer thread: the blocking `write_all` to the master lives here, off
        // the event loop. Drains the writer channel in order (single consumer →
        // FIFO, so a paste body always precedes its later submitting Enter).
        // Ends when the Sender is dropped (`kill`) or a write fails (child gone
        // / PTY closed) — at which point a write blocked on a non-reading child
        // unwinds via the broken-pipe error and the thread exits.
        let (writer_tx, writer_rx) =
            mpsc::sync_channel::<(Vec<u8>, u64)>(Self::WRITER_CHANNEL_BOUND);
        let enters = Arc::new(Mutex::new(EnterLog::default()));
        let log = Arc::clone(&enters);
        let writer_thread = std::thread::Builder::new()
            .name("caucus-pty-writer".to_string())
            .spawn(move || {
                while let Ok((chunk, end)) = writer_rx.recv() {
                    let enter = chunk.contains(&b'\r');
                    if enter && let Ok(mut log) = log.lock() {
                        log.begin(end, crate::signal::mono_ns());
                    }
                    if writer.write_all(&chunk).is_err() || writer.flush().is_err() {
                        break;
                    }
                    if enter && let Ok(mut log) = log.lock() {
                        log.written(end, crate::signal::mono_ns());
                    }
                }
            })
            .map_err(PtyError::Io)?;

        Ok(Self {
            size,
            master: Some(pair.master),
            child,
            writer_tx: Some(writer_tx),
            input_end: 0,
            enters,
            rx: Some(rx),
            reader: Some(reader),
            writer: Some(writer_thread),
            hung_up_at: None,
        })
    }

    /// Current PTY size, `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        (self.size.cols, self.size.rows)
    }

    /// Read available output bytes from the PTY master (non-blocking).
    ///
    /// Drains every chunk the reader thread has queued so far. Returns an
    /// empty `Vec` when nothing is pending; the disconnected channel (reader
    /// thread finished after the child exited) is also reported as empty so
    /// callers keep draining without erroring on a clean exit.
    pub(crate) fn read(&mut self) -> Result<Vec<u8>, PtyError> {
        let mut out = Vec::new();
        // Drain every queued chunk; any error ends the drain — `Empty` means
        // nothing pending, `Disconnected` means the reader thread finished
        // after a clean child exit. Both surface as an empty (or partial) read.
        if let Some(rx) = &self.rx {
            while let Ok(chunk) = rx.try_recv() {
                out.extend_from_slice(&chunk);
            }
        }
        Ok(out)
    }

    /// Enqueue input bytes for the PTY master — the fully bidirectional input
    /// path (`docs/design.md` §0 #11).
    ///
    /// Non-blocking: the bytes are handed to the per-panel writer thread, which
    /// performs the blocking `write_all` off the event loop. `Ok` therefore
    /// means "queued", not "delivered to the kernel" — the decoupling that
    /// stops a non-reading agent from stalling the whole multiplexer. Two
    /// errors, both leaving the input un-queued: [`PtyError::WriterClosed`] when
    /// the writer thread has gone (the PTY was killed — the panel is dead), and
    /// [`PtyError::WriterFull`] when the bounded queue is full because the child
    /// has stopped draining its stdin (transient — the caller may retry).
    pub(crate) fn write(&mut self, bytes: &[u8]) -> Result<(), PtyError> {
        self.write_at(self.input_end, bytes)
    }

    /// [`LocalPty::write`] of `bytes` that start at input offset `start`, as
    /// a sub-host daemon counts its main's input.
    pub(crate) fn write_at(&mut self, start: u64, bytes: &[u8]) -> Result<(), PtyError> {
        let end = start + bytes.len() as u64;
        match &self.writer_tx {
            // `try_send` keeps this non-blocking: a wedged child fills the queue
            // but never stalls the event loop. `Full` is transient back-pressure;
            // `Disconnected` means the writer thread is gone (panel dead).
            Some(tx) => tx.try_send((bytes.to_vec(), end)).map_err(|e| match e {
                mpsc::TrySendError::Full(_) => PtyError::WriterFull,
                mpsc::TrySendError::Disconnected(_) => PtyError::WriterClosed,
            })?,
            None => return Err(PtyError::WriterClosed),
        }
        self.input_end = end;
        Ok(())
    }

    /// The input offset past the last byte queued.
    pub(crate) fn input_end(&self) -> u64 {
        self.input_end
    }

    /// Whether this machine can read its child's birth environment.
    pub(crate) fn birth_env_readable(&self) -> bool {
        self.child
            .process_id()
            .is_some_and(crate::signal::post::birth_env_readable)
    }

    /// The input offset past the last Enter this machine wrote whose `edge`
    /// came before a hook fired at `fired_ns` on its clock
    /// ([`EnterLog::before`]).
    pub(crate) fn entered_before(&self, fired_ns: u64, edge: EnterEdge) -> Option<u64> {
        self.enters.lock().ok()?.before(fired_ns, edge)
    }

    /// Whether the child agent process is still running.
    ///
    /// Non-blocking: a [`Child::try_wait`] probe. A child that has exited (or
    /// whose status can no longer be read) reports `false`, so the panel
    /// event loop can transition the panel to `Exited` and reflow.
    pub(crate) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Resize the PTY (on layout reflow).
    pub(crate) fn resize(&mut self, cols: u16, rows: u16) -> Result<(), PtyError> {
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        if let Some(master) = &self.master {
            master
                .resize(size)
                .map_err(|e| PtyError::Open(e.to_string()))?;
        }
        self.size = size;
        Ok(())
    }

    /// Send the child `SIGHUP` once and return when it was sent. `kill` gives
    /// the child [`HANGUP_GRACE`](Self::HANGUP_GRACE) from then, so hanging
    /// up several panels before killing any lets their exits overlap.
    pub(crate) fn hang_up(&mut self) -> Instant {
        let child = &mut self.child;
        *self.hung_up_at.get_or_insert_with(|| {
            // Unreaped, the child still owns its pid, so no other process can.
            if matches!(child.try_wait(), Ok(None))
                && let Some(pid) = child.process_id()
            {
                // SAFETY: `kill` has no preconditions; a failure is ignored.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGHUP);
                }
            }
            Instant::now()
        })
    }

    /// Kill the child process and tear down the PTY in bounded time.
    ///
    /// Single owner of PTY destruction (Invariant I-5). A naive
    /// `child.kill()` then `wait` then join leaves three failure modes open;
    /// teardown closes each so the event loop never hangs and nothing leaks:
    ///
    /// 1. **The reader is parked in `send` on a full channel.** When the event
    ///    loop stopped draining while a panel firehosed output, the reader
    ///    thread blocks in `send`; killing the child does not wake it. Dropping
    ///    the receiver makes that `send` return `Err`, so the thread exits and
    ///    the join completes.
    /// 2. **The child is wedged in a PTY write.** A firehosing child whose
    ///    output filled the master buffer blocks in `write`; macOS does not
    ///    interrupt that write even for `SIGKILL`, so neither the signal nor
    ///    `wait` makes progress. Closing every master-side fd makes the write
    ///    fail with `EIO`, which is the only thing that unwedges the child.
    /// 3. **Descendants outlive the direct child.** The agent (`claude`) spawns
    ///    its own children — MCP servers, language servers, helpers — that share
    ///    the child's process group. `SIGHUP` reaches only the direct child, so
    ///    those descendants survive as orphans after every teardown.
    ///    The child is a session leader (`portable-pty` calls `setsid`), so its
    ///    process-group id equals its pid; one `SIGKILL` to that whole group
    ///    reaps them. On Linux a surviving descendant also holds the slave open,
    ///    so reaping the group is additionally what lets the reader see EOF;
    ///    macOS revokes the controlling terminal when the session leader exits,
    ///    so there the group kill is purely leak prevention.
    pub(crate) fn kill(&mut self) -> Result<(), PtyError> {
        // 1. Graceful: the agent persists its state on `SIGHUP` — Claude Code
        //    clears the record whose survival turns its next launch's
        //    fullscreen off — so it must not be killed mid-exit. Draining its
        //    output keeps a parked reader from blocking its final writes.
        let deadline = self.hang_up() + Self::HANGUP_GRACE;
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            if let Some(rx) = &self.rx {
                while rx.try_recv().is_ok() {}
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // 2. Forceful, whole-group: a child still running past its grace, and
        //    every descendant (failure mode 3). `killpg` to the group the
        //    child leads reaps every descendant so none leaks; on Linux it is
        //    also what closes their slave handles so the reader can reach EOF.
        //    Best-effort: `ESRCH`/`EPERM` on an already-dead or unsignalable
        //    group is fine. caucus is unaffected — the group is the child's own
        //    (it called `setsid`), not caucus's.
        #[cfg(unix)]
        if let Some(pid) = self.child.process_id() {
            let pid = pid as libc::pid_t;
            // SAFETY: best-effort `SIGKILL` to the child's process group; the
            // return value is deliberately ignored.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }

        // 3. Unwedge and tear down the I/O threads, closing every master-side fd
        //    so a child blocked in a PTY write (the firehose case `SIGKILL` does
        //    not interrupt) fails with `EIO` and exits:
        //    a. Drop the reader's receiver so a reader parked in `send` on a full
        //       channel returns `Err`, breaks, and drops its master-reader clone.
        self.rx = None;
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        //    b. Drop the writer Sender so the writer thread exits and drops its
        //       master writer.
        self.writer_tx = None;
        if let Some(handle) = self.writer.take() {
            let _ = handle.join();
        }
        //    c. Drop our own master handle — the last master-side reference. The
        //       child's slave write now fails with `EIO` and the child exits, so
        //       the reap below collects it here rather than leaving it wedged
        //       until the `Pty` itself is dropped.
        self.master = None;

        // 4. Reap so the child is not left a zombie. Bounded: every path above
        //    drives the child toward exit, but the event loop must never block
        //    indefinitely on `wait`, so poll `try_wait` for a short window and
        //    give up (leaving the OS to reap) rather than hang.
        for _ in 0..50 {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        Ok(())
    }
}

impl Drop for LocalPty {
    /// Backstop teardown: if a `LocalPty` is dropped without an explicit
    /// `kill`, still kill the child and join the reader thread so nothing leaks.
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

/// A panel's terminal: a PTY on this machine, or one owned by a sub-host
/// daemon and reached over its [`HostLink`](crate::host::HostLink).
pub enum Pty {
    Local(LocalPty),
    Remote(crate::host::RemotePty),
}

impl Pty {
    /// Spawn `command` in a local PTY sized `cols x rows`.
    pub(crate) fn spawn(command: &PtyCommand, cols: u16, rows: u16) -> Result<Self, PtyError> {
        LocalPty::spawn(command, cols, rows).map(Pty::Local)
    }

    /// The sub-host this PTY runs on, or `None` for a local one.
    pub fn host(&self) -> Option<&str> {
        match self {
            Pty::Local(_) => None,
            Pty::Remote(remote) => Some(remote.host()),
        }
    }

    /// Whether output the panel makes now reaches this process: always for a
    /// local PTY, only while its host link is up for a remote one.
    pub(crate) fn feed_live(&self) -> bool {
        match self {
            Pty::Local(_) => true,
            Pty::Remote(remote) => remote.feed_live(),
        }
    }

    /// Current PTY size, `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        match self {
            Pty::Local(local) => local.size(),
            Pty::Remote(remote) => remote.size(),
        }
    }

    pub(crate) fn read(&mut self) -> Result<Vec<u8>, PtyError> {
        match self {
            Pty::Local(local) => local.read(),
            Pty::Remote(remote) => remote.read(),
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> Result<(), PtyError> {
        match self {
            Pty::Local(local) => local.write(bytes),
            Pty::Remote(remote) => remote.write(bytes),
        }
    }

    /// The input offset past the last byte written, counted from the spawn
    /// as the machine the panel runs on counts it.
    pub(crate) fn input_end(&self) -> u64 {
        match self {
            Pty::Local(local) => local.input_end(),
            Pty::Remote(remote) => remote.input_end(),
        }
    }

    /// [`LocalPty::birth_env_readable`] of a panel on this machine. A
    /// sub-host's child is not read from here, and answers `true`.
    pub(crate) fn birth_env_readable(&self) -> bool {
        match self {
            Pty::Local(local) => local.birth_env_readable(),
            Pty::Remote(_) => true,
        }
    }

    /// [`LocalPty::entered_before`] of a panel on this machine. A sub-host's
    /// is told by its host with the signal, never worked out here.
    pub(crate) fn entered_before(&self, fired_ns: u64, edge: EnterEdge) -> Option<u64> {
        match self {
            Pty::Local(local) => local.entered_before(fired_ns, edge),
            Pty::Remote(_) => None,
        }
    }

    pub(crate) fn is_alive(&mut self) -> bool {
        match self {
            Pty::Local(local) => local.is_alive(),
            Pty::Remote(remote) => remote.is_alive(),
        }
    }

    pub(crate) fn resize(&mut self, cols: u16, rows: u16) -> Result<(), PtyError> {
        match self {
            Pty::Local(local) => local.resize(cols, rows),
            Pty::Remote(remote) => remote.resize(cols, rows),
        }
    }

    pub(crate) fn kill(&mut self) -> Result<(), PtyError> {
        match self {
            Pty::Local(local) => local.kill(),
            Pty::Remote(remote) => remote.kill(),
        }
    }

    /// Start a local child's exit grace ([`LocalPty::hang_up`]). A remote
    /// `kill` already returns at once; the daemon waits out the grace.
    pub(crate) fn hang_up(&mut self) {
        if let Pty::Local(local) = self {
            local.hang_up();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The log answers with the offset past the last Enter whose asked-for
    /// edge came strictly before the fire time: none yet is offset 0, an
    /// Enter still being written has begun but not ended, and a time older
    /// than the Enters it still keeps is not known.
    #[test]
    fn an_enter_log_answers_by_the_last_enter_before_the_fire() {
        let (begun, written) = (EnterEdge::Begun, EnterEdge::Written);
        let mut log = EnterLog::default();
        assert_eq!(log.before(5, written), Some(0));
        log.begin(10, 100);
        log.written(10, 110);
        log.begin(20, 200);
        assert_eq!(log.before(100, begun), Some(0));
        assert_eq!(log.before(105, begun), Some(10));
        assert_eq!(log.before(105, written), Some(0));
        assert_eq!(log.before(250, begun), Some(20));
        assert_eq!(log.before(250, written), Some(10), "20 is still written");
        log.written(20, 260);
        assert_eq!(log.before(261, written), Some(20));
        for n in 0..EnterLog::KEPT as u64 - 1 {
            log.begin(30 + n, 300 + n);
            log.written(30 + n, 300 + n);
        }
        assert_eq!(log.before(150, begun), Some(10), "the one let go answers");
        assert_eq!(log.before(50, begun), None, "older than the log keeps");
    }
    use std::time::{Duration, Instant};

    /// While a child that reads nothing yet holds an Enter's write up, the
    /// hook a local command ends with counts it, as that Enter may be what
    /// set it off; a Stop does not, being of the turn before, until the
    /// write is done.
    #[test]
    fn only_a_commands_own_hook_counts_an_enter_still_being_written() {
        use crate::session::id::{PanelId, SessionId};
        use crate::signal::{
            CompactTrigger, LifecycleKind, LifecycleSignal, SignalEvent, TurnKind, TurnSignal,
        };
        let (session, panel) = (SessionId::new(), PanelId::new());
        let compacted = SignalEvent::Lifecycle(LifecycleSignal::now(
            session,
            panel,
            LifecycleKind::PostCompact {
                trigger: CompactTrigger::Manual,
            },
            serde_json::Value::Null,
        ));
        let stop = SignalEvent::Turn(TurnSignal::now(
            session,
            panel,
            TurnKind::Stop,
            None,
            serde_json::Value::Null,
        ));
        let size = 1 << 20;
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec![
            "-c".into(),
            format!(
                "stty raw -echo; echo ready; sleep 1; head -c {} >/dev/null; echo drained",
                size + 1
            )
            .into(),
        ];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();
        drain_until(&mut pty, "ready");
        let mut chunk = vec![b'a'; size];
        chunk.push(b'\r');
        pty.write(&chunk).unwrap();
        let end = chunk.len() as u64;
        let at = |pty: &Pty, hook: &SignalEvent| {
            pty.entered_before(crate::signal::mono_ns(), hook.enter_edge())
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        let begun = loop {
            if at(&pty, &compacted) == Some(end) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let stop_during = at(&pty, &stop);
        drain_until(&mut pty, "drained");
        let stop_after = at(&pty, &stop);
        pty.kill().unwrap();
        assert!(begun, "its command's hook did not count it while written");
        assert_eq!(stop_during, Some(0), "a Stop counted it while written");
        assert_eq!(stop_after, Some(end));
    }

    #[test]
    fn pty_command_constructor() {
        let cmd = PtyCommand::new("claude");
        assert_eq!(cmd.program, OsString::from("claude"));
        assert!(cmd.args.is_empty());
    }

    #[test]
    fn spawn_records_size() {
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "true".into()];
        let pty = Pty::spawn(&cmd, 80, 24).unwrap();
        assert_eq!(pty.size(), (80, 24));
    }

    /// Read the child's output until it holds `needle`, or a deadline passes.
    fn drain_until(pty: &mut Pty, needle: &str) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = Vec::new();
        while !String::from_utf8_lossy(&out).contains(needle) && Instant::now() < deadline {
            out.extend(pty.read().unwrap());
            std::thread::sleep(Duration::from_millis(10));
        }
        out
    }

    #[test]
    fn spawn_then_read_captures_child_output() {
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "printf hi".into()];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        let out = drain_until(&mut pty, "hi");
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains("hi"),
            "expected child output 'hi', got {text:?}"
        );

        pty.kill().unwrap();
    }

    #[test]
    fn reader_channel_applies_backpressure_without_loss() {
        // A child emits more than the reader channel can buffer
        // (READER_CHANNEL_BOUND × 8 KiB ≈ 8 MiB). The reader thread blocks on a
        // full queue and resumes as the consumer drains, so every byte still
        // arrives — bounded memory, no loss, no deadlock. /dev/zero has no
        // newlines, so PTY output processing cannot change the byte count.
        const TOTAL: usize = 12 * 1024 * 1024; // > the ~8 MiB channel bound
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), format!("head -c {TOTAL} /dev/zero").into()];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        let mut got = 0usize;
        let deadline = Instant::now() + Duration::from_secs(30);
        while got < TOTAL && Instant::now() < deadline {
            let chunk = pty.read().unwrap();
            if chunk.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            } else {
                got += chunk.len();
            }
        }
        assert_eq!(got, TOTAL, "every byte flows through the bounded channel");

        pty.kill().unwrap();
    }

    #[test]
    fn env_vars_reach_the_child() {
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "printf %s \"$CAUCUS_PANEL_ID\"".into()];
        cmd.env
            .insert("CAUCUS_PANEL_ID".to_string(), "panel-7".to_string());
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        let out = drain_until(&mut pty, "panel-7");
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains("panel-7"),
            "expected injected env in child output, got {text:?}"
        );

        pty.kill().unwrap();
    }

    /// The panel child sees the grid's terminal identity, not the outer
    /// terminal's: `TERM` names what the grid emulates, and the host
    /// identity/control vars are scrubbed even when caucus itself runs
    /// inside tmux (the regression this guards: a tmux-hosted caucus leaked
    /// `TERM=tmux-256color` + `$TMUX` into every panel agent). A claude that
    /// started caucus leaves no `CLAUDE_PID` for the panel's own to be born
    /// with.
    #[test]
    fn panel_child_sees_the_grid_terminal_identity_not_the_outer_one() {
        // Simulate a tmux-hosted caucus. Safe under nextest (one process per
        // test); no other test in this crate reads these vars.
        unsafe {
            std::env::set_var("TMUX", "/tmp/tmux-0/default,1,0");
            std::env::set_var("TMUX_PANE", "%0");
            std::env::set_var("COLORTERM", "truecolor");
            std::env::set_var("CLAUDE_PID", "4242");
        }
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec![
            "-c".into(),
            "printf %s \"$TERM,${TMUX:-unset},${TMUX_PANE:-unset},${COLORTERM:-unset},${CLAUDE_PID:-unset}\""
                .into(),
        ];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        let out = drain_until(&mut pty, "xterm-256color,unset,unset,unset,unset");
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains("xterm-256color,unset,unset,unset,unset"),
            "expected the grid identity with host vars scrubbed, got {text:?}"
        );

        pty.kill().unwrap();
        unsafe {
            std::env::remove_var("TMUX");
            std::env::remove_var("TMUX_PANE");
            std::env::remove_var("COLORTERM");
            std::env::remove_var("CLAUDE_PID");
        }
    }

    /// An explicit `PtyCommand::env` entry is layered after the identity
    /// defaults, so a caller can still override `TERM` deliberately.
    #[test]
    fn explicit_env_entry_overrides_the_default_term() {
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "printf %s \"$TERM\"".into()];
        cmd.env.insert("TERM".to_string(), "dumb".to_string());
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        let out = drain_until(&mut pty, "dumb");
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains("dumb"),
            "expected the explicit TERM override, got {text:?}"
        );

        pty.kill().unwrap();
    }

    #[test]
    fn write_then_read_round_trips_through_cat() {
        // `cat` echoes stdin back to stdout; on a PTY the line discipline
        // also echoes the input, so the written bytes appear at least once.
        let cmd = PtyCommand::new("/bin/cat");
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        pty.write(b"caucus-roundtrip\n").unwrap();
        let out = drain_until(&mut pty, "caucus-roundtrip");
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains("caucus-roundtrip"),
            "expected written bytes echoed back, got {text:?}"
        );

        pty.kill().unwrap();
    }

    #[test]
    fn write_does_not_block_on_a_non_reading_child() {
        // A child that never reads its stdin: a synchronous `write_all` to the
        // PTY master blocks once the kernel input buffer fills. The writer
        // thread makes `write` a non-blocking enqueue, so even a multi-megabyte
        // write returns immediately — the event loop is never stalled by a
        // wedged agent. This is the regression guard for that stall class.
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "sleep 5".into()];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        let big = vec![b'x'; 1 << 20]; // 1 MiB — far over any PTY input buffer.
        let start = Instant::now();
        pty.write(&big).unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "write blocked for {elapsed:?}; it must enqueue and return at once"
        );

        pty.kill().unwrap();
    }

    #[test]
    fn write_reports_full_instead_of_growing_without_bound() {
        // A child that never drains its stdin wedges the writer thread on its
        // blocking `write_all`; the bounded queue behind it then fills. `write`
        // must report `WriterFull` (non-blocking back-pressure) within roughly
        // `WRITER_CHANNEL_BOUND` chunks rather than queueing forever, and must
        // never block the event loop. This is the regression guard for the
        // unbounded-writer-queue class.
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "sleep 30".into()];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        // Chunks larger than the kernel PTY input queue so the writer thread
        // wedges almost immediately and stops draining the channel.
        let chunk = vec![b'x'; 8192];
        let mut full_at = None;
        let ceiling = LocalPty::WRITER_CHANNEL_BOUND + 256;
        for i in 0..ceiling {
            let start = Instant::now();
            let result = pty.write(&chunk);
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "write blocked on iteration {i}; it must never block the event loop"
            );
            match result {
                Ok(()) => continue,
                Err(PtyError::WriterFull) => {
                    full_at = Some(i);
                    break;
                }
                Err(e) => panic!("unexpected write error on iteration {i}: {e}"),
            }
        }
        let full_at =
            full_at.expect("writer queue never reported WriterFull; it grew without bound");
        assert!(
            full_at >= 1,
            "WriterFull on the very first write ({full_at}); the queue should buffer first"
        );

        pty.kill().unwrap();
    }

    #[test]
    fn kill_completes_when_the_reader_channel_is_full() {
        // A child firehoses output while the event loop never drains, so the
        // reader thread fills the bounded channel and parks in `send`. `kill`
        // must still return promptly: it drops the receiver, which makes that
        // `send` return `Err` so the reader thread exits and the join completes.
        // Without the drop the join hangs forever and freezes the multiplexer.
        //
        // `exec head …` so the child *is* `head` (no forked shell that could
        // outlive SIGHUP and keep the PTY open — that orphan case is covered by
        // the process-group teardown test). 64 MiB ≫ the ~8 MiB channel bound,
        // so with no consumer draining the reader is parked in `send` — not
        // waiting on `read` — when we kill.
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "exec head -c 67108864 /dev/zero".into()];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();
        // Let the reader fill the channel and block on `send`; we never read.
        std::thread::sleep(Duration::from_millis(500));

        let start = Instant::now();
        pty.kill().unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "kill blocked for {elapsed:?}; dropping the receiver must unblock the reader"
        );
    }

    #[test]
    fn kill_reaps_the_childs_whole_process_group() {
        // The agent the child runs spawns its own children — MCP servers,
        // language servers, helpers — that share the child's process group (the
        // child is the session leader, since `portable-pty` calls `setsid`).
        // `portable-pty`'s kill signals only the direct child, so without a
        // group-wide SIGKILL those descendants survive as orphans after every
        // panel teardown. `kill` must reap the whole group.
        //
        // The descendant here both ignores SIGHUP and `exec`s `sleep`, so
        // neither the SIGHUP `portable-pty` sends nor the SIGHUP the kernel
        // delivers when the session leader exits (and the controlling terminal
        // is revoked) can stop it — only the uncatchable group SIGKILL does. A
        // unique sleep interval lets us detect a survivor by command line.
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec![
            "-c".into(),
            "(trap '' HUP; exec sleep 31337) & echo started; wait".into(),
        ];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();
        let sleeping = || {
            let found = std::process::Command::new("pgrep")
                .args(["-f", "^sleep 31337$"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&found.stdout).trim().to_owned()
        };
        // Its `sleep` running means the descendant ignores SIGHUP: the
        // disposition survives the exec.
        let deadline = Instant::now() + Duration::from_secs(5);
        while sleeping().is_empty() {
            assert!(Instant::now() < deadline, "the descendant never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        let start = Instant::now();
        pty.kill().unwrap();
        let elapsed = start.elapsed();

        // The group SIGKILL lands in its own time.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut survivors = sleeping();
        while !survivors.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            survivors = sleeping();
        }
        // Best-effort cleanup so a failed assertion never leaks the process on.
        for pid in survivors.split_whitespace() {
            let _ = std::process::Command::new("kill")
                .args(["-9", pid])
                .status();
        }

        assert!(
            elapsed < Duration::from_secs(5),
            "kill blocked for {elapsed:?}; teardown must stay bounded"
        );
        assert!(
            survivors.is_empty(),
            "descendant {survivors:?} survived kill; the child's process group was not reaped"
        );
    }

    /// A child whose `SIGHUP` handler takes longer than `portable-pty`'s
    /// 200 ms grace still finishes it: `kill` waits for the child to exit.
    #[test]
    fn kill_lets_the_child_finish_its_hangup_handler() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("exited");
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec![
            "-c".into(),
            "trap 'sleep 0.5; : > \"$0\"; exit 0' HUP; echo ready; while :; do sleep 0.05; done"
                .into(),
            marker.clone().into(),
        ];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();
        let out = drain_until(&mut pty, "ready");
        assert!(String::from_utf8_lossy(&out).contains("ready"), "{out:?}");

        pty.kill().unwrap();
        assert!(marker.exists(), "the child was killed inside its handler");
    }

    #[test]
    fn write_after_kill_reports_writer_closed() {
        let cmd = PtyCommand::new("/bin/cat");
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();
        pty.kill().unwrap();
        assert!(matches!(pty.write(b"x"), Err(PtyError::WriterClosed)));
    }

    #[test]
    fn resize_updates_stored_size() {
        let cmd = PtyCommand::new("/bin/cat");
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();
        pty.resize(120, 40).unwrap();
        assert_eq!(pty.size(), (120, 40));
        pty.kill().unwrap();
    }

    #[test]
    fn kill_is_idempotent_and_read_after_exit_is_empty_ok() {
        let mut cmd = PtyCommand::new("/bin/sh");
        cmd.args = vec!["-c".into(), "true".into()];
        let mut pty = Pty::spawn(&cmd, 80, 24).unwrap();

        pty.kill().unwrap();
        // Second kill must not panic or error.
        pty.kill().unwrap();
        // Reading after the child exited returns Ok(empty), never an error.
        assert!(pty.read().unwrap().is_empty());
    }
}
