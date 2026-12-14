//! `caucus signal post` / `caucus signal codex-notify` clients
//! (`docs/design.md` §7.3).
//!
//! The Claude `Stop` hook script (`~/.claude/hooks/caucus-turn-signal`) `exec`s
//! `caucus signal post`. This module is that subcommand's body: connect to
//! the session's unix socket, read the hook payload from stdin, lift
//! `last_message` out of it, and write one JSON line — a [`TurnSignal`] —
//! to the socket. No files, no polling: the caucus process reads the line
//! live (Invariant I-6's socket).
//!
//! codex has no `Stop` hook; instead it invokes a `notify` program on
//! `agent-turn-complete`, passing the event JSON as an argument. `run_codex_notify`
//! is that program's body — it posts the *same* `Stop` [`TurnSignal`], so both
//! backends settle a panel through one turn-completion owner (`handle_signal`).

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::session::id::{PanelId, SessionId};

use super::MAX_REPLY_LINE_BYTES;
use super::{
    AgentNote, CompactTrigger, HookClaude, LifecycleKind, LifecycleSignal, NoteKind, SignalReply,
    StartedBy, TurnKind, TurnSignal, UnboundSignal,
};

/// How long the client waits for the server's one reply line — the client
/// half of the reply-timeout ladder (`docs/design.md` §7.6): above the
/// server's own wait (`server::HOOK_REPLY_WAIT`, 1500ms), so on a slow tick
/// the *server* resolves first with an explicit allow line and this timeout
/// only fires when caucus is truly gone; far below Claude's hook timeout
/// (600s default).
const HOOK_REPLY_READ_TIMEOUT: Duration = Duration::from_millis(2500);

/// Run `caucus signal post`.
///
/// Mirrors the CLI `caucus signal post --sock <s> --session <id> --panel <id>
/// --kind <k>` (`docs/design.md` §7.3 / §10). Reads the Claude hook payload as
/// JSON from `stdin`, builds a [`TurnSignal`], and writes it as one
/// newline-terminated JSON line to the socket at `sock_path`.
///
/// With `wants_reply` (the `CAUCUS_HOOK_REPLY=1` env caucus injects into the
/// claude main panel, §7.6) the signal asks the server for a directive and
/// one reply line is read back: a `deliver` reply prints Claude's Stop-hook
/// block JSON on stdout — Claude then continues the same turn with the reply's
/// `reason` (a due round's summary) as feedback. Every other outcome — allow,
/// timeout, EOF, an unparseable or unknown reply — prints nothing, and the
/// turn ends exactly as it does today (fail-open).
///
/// This is a short-lived client process invoked once per turn by the hook;
/// it uses blocking std sockets — no async runtime is needed.
pub(crate) fn run(
    sock_path: &Path,
    session_id: SessionId,
    panel_id: PanelId,
    kind: TurnKind,
    wants_reply: bool,
) -> Result<()> {
    let mut payload_text = String::new();
    std::io::stdin()
        .read_to_string(&mut payload_text)
        .context("read Claude hook payload from stdin")?;

    // The hook payload is JSON; if stdin was empty or unparseable, fall back
    // to a null payload rather than failing the agent's turn.
    let raw_hook_payload: serde_json::Value =
        serde_json::from_str(payload_text.trim()).unwrap_or(serde_json::Value::Null);

    let last_message = extract_last_message(&raw_hook_payload);

    let mut signal = TurnSignal::now(session_id, panel_id, kind, last_message, raw_hook_payload);
    signal.wants_reply = wants_reply;
    signal.claude = hook_claude();
    if let Some(path) = signal.transcript_path.as_deref() {
        let from = signal
            .claude
            .map_or(0, |claude| floor(&floors(sock_path), claude.pid, path));
        if let Some(view) = read_queue(path, from, signal.prompt_id()) {
            signal.queued_prompts = Some(view.queued);
            signal.prompts_taken = view.taken;
        }
    }
    if !wants_reply {
        return send_line(sock_path, &signal);
    }
    let stream = send_line_on(sock_path, &signal)?;
    if let Some(reason) = read_deliver_reason(stream) {
        // Claude's Stop-hook block JSON: `reason` continues the same turn.
        println!(
            "{}",
            serde_json::json!({ "decision": "block", "reason": reason })
        );
    }
    Ok(())
}

/// Run `caucus signal post --discover` — the env-less fallback of [`run`]
/// (`docs/design.md` §7.8).
///
/// The exact path needs `CAUCUS_SOCK`/`CAUCUS_SESSION_ID`/`CAUCUS_PANEL_ID`,
/// which are inherited process env — and Claude Code can move a live
/// conversation into a process that inherited nothing from the panel's PTY
/// (the `claude daemon` re-hosts sessions across auto-update restarts and
/// crash recovery, `--fork-session`). The hook still fires there; without this
/// fallback every such turn signal silently dies and the panel wedges
/// `Working` forever.
///
/// So: build an [`UnboundSignal`] from the hook payload alone and post it to
/// **every** live caucus signal socket in the temp dir, and to this machine's
/// host daemon, which relays it to each main it serves. Each server resolves
/// from the payload whether the conversation is one of its panels
/// (`Multiplexer::handle_unbound_signal`); non-owners answer allow. One reply
/// line is read per socket — the owning server may ride a round delivery back
/// on it exactly as on the exact path — and the first deliver reason wins
/// (at most one server can own a conversation). Sockets that fail to connect
/// (stale files, another user's) are skipped; no socket at all is a quiet
/// no-op, matching the hook's behaviour on machines with no live caucus.
pub(crate) fn run_discover(kind: TurnKind) -> Result<()> {
    let mut payload_text = String::new();
    std::io::stdin()
        .read_to_string(&mut payload_text)
        .context("read Claude hook payload from stdin")?;
    let raw_hook_payload: serde_json::Value =
        serde_json::from_str(payload_text.trim()).unwrap_or(serde_json::Value::Null);
    let last_message = extract_last_message(&raw_hook_payload);
    let signal = UnboundSignal::now(kind, last_message, raw_hook_payload);

    let mut socks = discover_socks(&std::env::temp_dir());
    socks.extend(
        crate::host::HostPaths::resolve(None, None, None)
            .ok()
            .map(|paths| paths.signal_sock),
    );
    if let Some(reason) = broadcast_unbound(&socks, &signal) {
        println!(
            "{}",
            serde_json::json!({ "decision": "block", "reason": reason })
        );
    }
    Ok(())
}

/// Post `signal` to every socket in `socks`, reading one reply line per
/// socket; returns the first deliver reason, if any server sent one. Split
/// from [`run_discover`] so tests can point it at a temp dir.
fn broadcast_unbound(socks: &[std::path::PathBuf], signal: &UnboundSignal) -> Option<String> {
    let mut reason = None;
    for sock in socks {
        // A dead socket file or a foreign-user socket refuses the connect —
        // skip it; the signal still reaches every live server.
        let Ok(stream) = send_line_on(sock, signal) else {
            continue;
        };
        let delivered = read_deliver_reason(stream);
        if reason.is_none() {
            reason = delivered;
        }
    }
    reason
}

/// Every caucus *signal* socket under `dir`: `caucus-*.sock`, excluding the
/// MCP control sockets (`caucus-*-ctl.sock`), which speak a different
/// protocol and must never receive a signal line. Sorted for a deterministic
/// broadcast order.
fn discover_socks(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut socks: Vec<std::path::PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                name.starts_with("caucus-")
                    && name.ends_with(".sock")
                    && !name.ends_with("-ctl.sock")
            })
        })
        .collect();
    socks.sort();
    socks
}

/// Which lifecycle hook invoked `caucus signal post` — the CLI-level selector
/// for [`run_lifecycle`]. The hook payload's own discriminating field
/// (`trigger` for `PostCompact`, `source` for `SessionStart`) is read from
/// stdin, so this only names the hook, never its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleHook {
    PostCompact,
    SessionStart,
    PromptSubmit,
}

/// Longest prompt, JSON-escaped, a prompt-submit signal carries; a longer one
/// is posted without its text, as the line would pass the socket's cap.
const MAX_POSTED_PROMPT_BYTES: usize = 768 * 1024;

/// Run `caucus signal post --kind post-compact|session-start|prompt-submit` —
/// post one [`LifecycleSignal`] from a Claude Code `PostCompact` /
/// `SessionStart` / `UserPromptSubmit` hook.
///
/// Reads the hook payload from stdin like [`run`] and lifts the discriminating
/// field out of it: `trigger` (`manual` / `auto`) for `PostCompact`, `source`
/// (`startup` / `resume` / `clear` / `compact`) for `SessionStart`, the prompt
/// and its `prompt_id` for `UserPromptSubmit`. A payload whose field is absent
/// or (for `trigger`) unknown posts nothing — it does not even open the
/// socket: with no readable discriminant the runtime could take no decision
/// from the line, and a hook process must never fail the panel it runs in.
/// Never prints to stdout: `SessionStart` and `UserPromptSubmit` hook stdout
/// is injected into the agent's context by Claude Code, so any output here
/// would leak into the panel's conversation.
pub(crate) fn run_lifecycle(
    sock_path: &Path,
    session_id: SessionId,
    panel_id: PanelId,
    hook: LifecycleHook,
) -> Result<()> {
    let mut payload_text = String::new();
    std::io::stdin()
        .read_to_string(&mut payload_text)
        .context("read Claude hook payload from stdin")?;
    let mut raw: serde_json::Value =
        serde_json::from_str(payload_text.trim()).unwrap_or(serde_json::Value::Null);
    let Some(kind) = lifecycle_kind(hook, &mut raw) else {
        return Ok(());
    };
    let mut signal = LifecycleSignal::now(session_id, panel_id, kind, raw);
    signal.claude = hook_claude();
    note_start(&floors(sock_path), &signal);
    send_line(sock_path, &signal)
}

/// Where the hooks posting to `sock_path` keep, for each claude by its pid,
/// the transcript offset it started writing at: beside the socket, named
/// after it, on the machine the claude runs on.
fn floors(sock_path: &Path) -> PathBuf {
    sock_path.with_extension("floors")
}

/// A claude starting a process (`startup`, `resume`) or a conversation
/// (`clear`) writes its transcript from its current end on: keep that
/// offset in `floors` for its Stop hooks ([`floor`]). A compaction goes on
/// in the same process. Files of claudes no longer running go.
fn note_start(floors: &Path, signal: &LifecycleSignal) {
    let LifecycleKind::SessionStart { source } = &signal.kind else {
        return;
    };
    let (Some(claude), Some(transcript)) = (
        signal.claude,
        super::extract_transcript_path(&signal.raw_hook_payload),
    ) else {
        return;
    };
    if !matches!(source.as_str(), "startup" | "resume" | "clear")
        || std::fs::create_dir_all(floors).is_err()
    {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(floors) {
        for entry in entries.flatten() {
            let gone = entry
                .file_name()
                .to_str()
                .and_then(|name| name.split('.').next()?.parse().ok())
                .is_some_and(|pid| !running(pid));
            if gone {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let floor = TranscriptFloor {
        offset: std::fs::metadata(&transcript).map_or(0, |meta| meta.len()),
        transcript,
    };
    let path = floors.join(claude.pid.to_string());
    let staged = path.with_extension("new");
    let written = serde_json::to_vec(&floor)
        .ok()
        .is_some_and(|bytes| std::fs::write(&staged, bytes).is_ok());
    if written {
        let _ = std::fs::rename(&staged, &path);
    }
}

/// The offset in `transcript` the claude `pid` started writing at, as its
/// SessionStart hook kept it in `floors`; 0, the whole transcript, when it
/// kept none for that transcript.
fn floor(floors: &Path, pid: u32, transcript: &Path) -> u64 {
    std::fs::read(floors.join(pid.to_string()))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<TranscriptFloor>(&bytes).ok())
        .filter(|floor| floor.transcript == transcript)
        .map_or(0, |floor| floor.offset)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TranscriptFloor {
    transcript: PathBuf,
    offset: u64,
}

fn running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing; it only checks the process exists.
    let sent = unsafe { libc::kill(pid, 0) };
    sent == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The lifecycle event `hook` reports in its payload `raw`, or `None` when
/// the payload names none. A submitted prompt moves out of `raw` into the
/// kind, so the line carries it once.
fn lifecycle_kind(hook: LifecycleHook, raw: &mut serde_json::Value) -> Option<LifecycleKind> {
    let field = |key: &str| {
        raw.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let kind = match hook {
        LifecycleHook::PostCompact => match field("trigger").as_deref() {
            Some("manual") => LifecycleKind::PostCompact {
                trigger: CompactTrigger::Manual,
            },
            Some("auto") => LifecycleKind::PostCompact {
                trigger: CompactTrigger::Auto,
            },
            // Unknown or absent trigger: no decision can be taken from it.
            _ => return None,
        },
        LifecycleHook::SessionStart => LifecycleKind::SessionStart {
            source: field("source")?,
        },
        LifecycleHook::PromptSubmit => {
            let prompt_id = field("prompt_id");
            let prompt = raw
                .as_object_mut()
                .and_then(|payload| payload.remove("prompt"))?;
            let prompt = serde_json::to_string(&prompt)
                .is_ok_and(|json| json.len() <= MAX_POSTED_PROMPT_BYTES)
                .then(|| prompt.as_str().map(str::to_string))
                .flatten();
            LifecycleKind::PromptSubmit { prompt_id, prompt }
        }
    };
    Some(kind)
}

/// What claude's transcript at `path` shows of its queue as the turn
/// `prompt_id` stops: how many prompts it holds queued, and how many
/// submitted prompts are in that turn. Claude writes a turn's queue
/// drain only after its Stop hooks run, so read from a Stop hook the queued
/// ones run as the next turn. The queue lives in the claude process, so it
/// is read from the offset `from` that process started writing at: one
/// killed with a prompt queued leaves its enqueue in a transcript a resume
/// goes on writing. A record this cannot read counts for nothing, and a
/// queue it cannot follow counts no lower than empty. `None` when the
/// transcript cannot be read.
pub(crate) fn read_queue(path: &Path, from: u64, prompt_id: Option<&str>) -> Option<QueueView> {
    use std::io::{BufRead, Seek};
    let mut file = std::fs::File::open(path).ok()?;
    let from = if file.metadata().ok()?.len() < from {
        0
    } else {
        from
    };
    file.seek(std::io::SeekFrom::Start(from)).ok()?;
    let mut transcript = std::io::BufReader::new(file);
    let mut line = Vec::new();
    let mut queued: u32 = 0;
    let mut turn_seen = false;
    let mut popped = false;
    // The turn's own prompt, once a record of the turn names its source:
    // `Some(None)` for a source this does not know.
    let mut opener: Option<Option<u32>> = None;
    let mut absorbed: u32 = 0;
    loop {
        line.clear();
        if transcript.read_until(b'\n', &mut line).ok()? == 0 || line.last() != Some(&b'\n') {
            // A turn no record of which names its source counts its own.
            let own = opener.unwrap_or(Some(1));
            return Some(QueueView {
                queued,
                taken: own
                    .filter(|_| turn_seen && !popped)
                    .map(|own| own + absorbed),
            });
        }
        let names_turn = opener.is_none()
            && prompt_id.is_some_and(|id| !id.is_empty() && contains(&line, id.as_bytes()));
        let absorbs = turn_seen && contains(&line, QUEUED_COMMAND);
        if !names_turn && !absorbs && !contains(&line, QUEUE_RECORD) {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        let field = |key: &str| record.get(key).and_then(serde_json::Value::as_str);
        match field("type") {
            Some("queue-operation") => match field("operation") {
                Some("enqueue") => queued = queued.saturating_add(1),
                Some("remove" | "dequeue") => queued = queued.saturating_sub(1),
                Some("popAll") => {
                    popped |= turn_seen;
                    queued = 0;
                }
                _ => {}
            },
            Some("user") if names_turn && field("promptId") == prompt_id => {
                turn_seen = true;
                opener = match field("promptSource") {
                    Some("typed" | "suggestion_accepted") => Some(Some(1)),
                    Some("queued" | "system") => Some(Some(0)),
                    Some(_) => Some(None),
                    None => None,
                };
            }
            Some("attachment") if absorbs => {
                let command = record.get("attachment");
                let mode = |key| command?.get(key)?.as_str();
                if mode("type") == Some("queued_command")
                    && mode("commandMode") != Some("task-notification")
                {
                    absorbed += 1;
                }
            }
            _ => {}
        }
    }
}

/// [`read_queue`]'s reading: see [`TurnSignal::queued_prompts`] and
/// [`TurnSignal::prompts_taken`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct QueueView {
    pub(crate) queued: u32,
    pub(crate) taken: Option<u32>,
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The type tag that marks a queue record in a claude transcript.
const QUEUE_RECORD: &[u8] = b"\"queue-operation\"";

/// The attachment type of a queued prompt claude took into a running turn.
const QUEUED_COMMAND: &[u8] = b"\"queued_command\"";

/// The claude that ran this hook process: the one `CLAUDE_PID` names.
fn hook_claude() -> Option<HookClaude> {
    Some(claude_of(std::env::var("CLAUDE_PID").ok()?.parse().ok()?))
}

/// The claude `pid`, read while it is running one of its hooks.
pub(crate) fn claude_of(pid: u32) -> HookClaude {
    let started_by = birth_env(pid).filter(|env| !env.is_empty()).map(|env| {
        env.split(|&b| b == 0)
            .take_while(|var| !var.is_empty())
            .find_map(|var| var.strip_prefix(b"CLAUDE_PID="))
            .and_then(|parent| std::str::from_utf8(parent).ok()?.parse().ok())
            .filter(|&parent| parent != pid)
            .map_or(StartedBy::NoClaude, StartedBy::Claude)
    });
    HookClaude { pid, started_by }
}

/// The environment the process `pid` was started with, NUL-separated.
#[cfg(target_os = "linux")]
fn birth_env(pid: u32) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/environ")).ok()
}

/// The environment the process `pid` was started with, NUL-separated.
#[cfg(target_os = "macos")]
fn birth_env(pid: u32) -> Option<Vec<u8>> {
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `KERN_ARGMAX` is an int, written to `argmax`, whose size `size` holds.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut argmax).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    let mut buf = vec![0u8; usize::try_from(argmax).ok()?];
    let mut size = buf.len();
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        libc::c_int::try_from(pid).ok()?,
    ];
    // SAFETY: `buf` has `size` writable bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    buf.truncate(size);
    // `argc`, the executable's path padded with NULs, `argc` arguments, the
    // environment, an empty string, and then strings the kernel adds.
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let rest = &buf[4..];
    let mut at = rest.iter().position(|&b| b == 0)?;
    while rest.get(at) == Some(&0) {
        at += 1;
    }
    let mut env = &rest[at..];
    for _ in 0..argc {
        let end = env.iter().position(|&b| b == 0)?;
        env = &env[end + 1..];
    }
    let mut len = 0;
    while env.get(len).is_some_and(|&b| b != 0) {
        len += env[len..].iter().position(|&b| b == 0)? + 1;
    }
    Some(env[..len].to_vec())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn birth_env(_pid: u32) -> Option<Vec<u8>> {
    None
}

/// Run `caucus signal note` — post one mid-turn [`AgentNote`].
///
/// Invoked by an agent from its own shell (the `--sock`/`--session`/`--panel`
/// flags default to the `CAUCUS_*` env caucus injects into every panel), so
/// unlike the hook clients above a human-readable error is worth surfacing:
/// the agent sees it and can tell the difference between a typo and a dead
/// session.
pub(crate) fn run_note(
    sock_path: &Path,
    session_id: SessionId,
    panel_id: PanelId,
    kind: NoteKind,
    body: String,
) -> Result<()> {
    let note = AgentNote::now(session_id, panel_id, kind, body);
    send_line(sock_path, &note)
}

/// Post `caucus task update`'s report ([`crate::task_cli`]) once it is
/// queued ([`send_line_queued`]), so a report made inside a turn is on the
/// queue before that turn's Stop signal, and the reminder check sees it.
pub(crate) fn run_task_report(
    sock_path: &Path,
    report: &crate::signal::TaskReportSignal,
) -> Result<()> {
    send_line_queued(sock_path, report)
}

/// Run `caucus signal codex-notify` — the codex counterpart of [`run`].
///
/// codex has no `Stop` hook; it invokes its `notify` program on
/// `agent-turn-complete`, appending the event JSON as a single argument (not
/// stdin). This parses that `payload`, and **only** for an
/// `agent-turn-complete` event posts the same `Stop` [`TurnSignal`] the claude
/// hook posts — so both backends land on one turn-completion owner. Any other
/// event type, or an absent/unparseable payload, is a silent no-op (it does
/// not even open the socket): codex fires `notify` for more than turn
/// completion, and only completion means the agent is idle again.
///
/// So is a completion from a thread that is not the panel's conversation by
/// codex's record under `codex_home` (a subagent, the title thread; see
/// `codex_home::is_top_level_thread`). A payload with no `thread-id`, or no
/// `codex_home`, cannot be classified and counts.
pub(crate) fn run_codex_notify(
    sock_path: &Path,
    session_id: SessionId,
    panel_id: PanelId,
    payload: Option<&str>,
    codex_home: Option<&Path>,
) -> Result<()> {
    let raw: serde_json::Value = payload
        .and_then(|p| serde_json::from_str(p.trim()).ok())
        .unwrap_or(serde_json::Value::Null);

    if raw.get("type").and_then(serde_json::Value::as_str) != Some("agent-turn-complete") {
        return Ok(());
    }
    if let Some(thread) = raw.get("thread-id").and_then(serde_json::Value::as_str)
        && let Some(home) = codex_home
        && !crate::agent::codex_home::is_top_level_thread(home, thread)
    {
        return Ok(());
    }

    let last_message = extract_last_message(&raw);
    let signal = TurnSignal::now(session_id, panel_id, TurnKind::Stop, last_message, raw);
    send_line(sock_path, &signal)
}

/// Write one newline-terminated JSON line to the socket at `sock_path`. The
/// single socket-write shared by every post path — the claude Stop hook
/// ([`run`]), codex notify ([`run_codex_notify`]), and mid-turn notes
/// ([`run_note`]).
fn send_line<T: serde::Serialize>(sock_path: &Path, value: &T) -> Result<()> {
    send_line_on(sock_path, value).map(drop)
}

/// [`send_line`], returning once the server has queued the line: it closes
/// the connection only after that, so what the caller does next reaches
/// caucus after it. A server that does not close within [`QUEUED_WAIT`] still
/// has the line in the socket buffer.
fn send_line_queued<T: serde::Serialize>(sock_path: &Path, value: &T) -> Result<()> {
    use std::io::Read;
    let mut stream = send_line_on(sock_path, value)?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .context("finish the signal line")?;
    stream
        .set_read_timeout(Some(QUEUED_WAIT))
        .context("set the queue wait")?;
    let mut sink = [0u8; 256];
    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
    Ok(())
}

/// Longest [`send_line_queued`] waits for the server to take its line.
const QUEUED_WAIT: Duration = Duration::from_secs(2);

/// [`send_line`], returning the connected stream so a reply-reading caller
/// ([`run`] under `wants_reply`) can keep the connection open for the server's
/// reply line.
fn send_line_on<T: serde::Serialize>(sock_path: &Path, value: &T) -> Result<UnixStream> {
    let mut line = serde_json::to_string(value).context("serialise signal line")?;
    line.push('\n');

    let mut stream = UnixStream::connect(sock_path)
        .with_context(|| format!("connect to caucus socket {}", sock_path.display()))?;
    std::io::Write::write_all(&mut stream, line.as_bytes())
        .context("write signal line to caucus socket")?;
    Ok(stream)
}

/// Read the server's one reply line off `stream` and extract a deliver reason.
///
/// Fail-open by construction: returns `None` — meaning "allow, print nothing"
/// — on a read timeout, EOF before a full line, an oversized line, a parse
/// failure, an unknown `action`, or an explicit allow. The hook must never
/// wedge or fail the main worker's turn because the caucus that answers is
/// old, gone, or slow; the only path that changes anything is a well-formed
/// deliver reply.
fn read_deliver_reason(stream: UnixStream) -> Option<String> {
    stream
        .set_read_timeout(Some(HOOK_REPLY_READ_TIMEOUT))
        .ok()?;
    let mut stream = stream;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.contains(&b'\n') {
        if buf.len() > MAX_REPLY_LINE_BYTES {
            return None;
        }
        match stream.read(&mut chunk) {
            // EOF: judge whatever arrived (a reply without a trailing newline).
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            // A signal interrupted the blocking read before the timeout fired —
            // retry, do not fail open. Treating EINTR as a timeout lets any
            // signal (a reaped subprocess's SIGCHLD, SIGWINCH, a profiler tick)
            // collapse the reply wait to a few milliseconds and drop a deliver
            // the server was still about to send, defeating the timeout ladder
            // (§7.6). This matches the EINTR handling the blocking reads in
            // `tui` and `pty` already use.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // A real read timeout (SO_RCVTIMEO) or transport error: fail open.
            Err(_) => return None,
        }
    }
    let line = buf.split(|&b| b == b'\n').next()?;
    match serde_json::from_slice(line) {
        Ok(SignalReply::Deliver { reason }) => Some(reason),
        // Allow, an unknown action, or garbage: nothing to inject.
        _ => None,
    }
}

/// Lift the agent's final assistant message out of a Claude hook payload.
///
/// The design (§7.3) names the field `last_message`; Claude hook payloads
/// have used `last_assistant_message` historically, and codex's notify JSON
/// uses the kebab-case `last-assistant-message`, so we accept any of them.
/// Returns `None` when none is present (the main worker falls back to reading
/// the panel's turn output — §8.5).
fn extract_last_message(payload: &serde_json::Value) -> Option<String> {
    for key in [
        "last_message",
        "last_assistant_message",
        "last-assistant-message",
    ] {
        if let Some(text) = payload.get(key).and_then(|v| v.as_str()) {
            return Some(text.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_last_message_reads_design_field() {
        let payload = serde_json::json!({ "last_message": "3 findings." });
        assert_eq!(
            extract_last_message(&payload).as_deref(),
            Some("3 findings.")
        );
    }

    #[test]
    fn extract_last_message_accepts_claude_field() {
        let payload = serde_json::json!({ "last_assistant_message": "done" });
        assert_eq!(extract_last_message(&payload).as_deref(), Some("done"));
    }

    #[test]
    fn extract_last_message_accepts_codex_kebab_field() {
        // codex's notify JSON uses the kebab-case key.
        let payload = serde_json::json!({ "last-assistant-message": "hi" });
        assert_eq!(extract_last_message(&payload).as_deref(), Some("hi"));
    }

    #[test]
    fn extract_last_message_absent_is_none() {
        let payload = serde_json::json!({ "stop_hook_active": true });
        assert_eq!(extract_last_message(&payload), None);
    }

    /// A non-`agent-turn-complete` codex event is a silent no-op: it must not
    /// even open the socket (so a missing socket is no error), since codex fires
    /// `notify` for events other than turn completion.
    #[test]
    fn codex_notify_ignores_non_turn_complete_events() {
        let res = run_codex_notify(
            Path::new("/nonexistent/caucus.sock"),
            SessionId::new(),
            PanelId::new(),
            Some(r#"{"type":"agent-turn-failed"}"#),
            None,
        );
        assert!(res.is_ok(), "non-completion notify must be a silent no-op");
    }

    /// An absent or unparseable payload is likewise a no-op rather than an error
    /// — the notify process never fails a codex turn.
    #[test]
    fn codex_notify_absent_or_unparseable_payload_is_a_no_op() {
        assert!(
            run_codex_notify(
                Path::new("/nonexistent/caucus.sock"),
                SessionId::new(),
                PanelId::new(),
                None,
                None,
            )
            .is_ok()
        );
        assert!(
            run_codex_notify(
                Path::new("/nonexistent/caucus.sock"),
                SessionId::new(),
                PanelId::new(),
                Some("not json"),
                None,
            )
            .is_ok()
        );
    }

    /// `run_codex_notify` on an `agent-turn-complete` event posts a `Stop`
    /// signal carrying the codex `last-assistant-message` — the same shape the
    /// claude Stop hook delivers, so `handle_signal` settles the panel.
    #[tokio::test]
    async fn codex_notify_posts_stop_with_last_message_on_turn_complete() {
        use crate::signal::server::SignalServer;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("caucus.sock");
        let mut server = SignalServer::bind(&sock).unwrap();

        let session_id = SessionId::new();
        let panel_id = PanelId::new();
        let payload =
            r#"{"type":"agent-turn-complete","last-assistant-message":"3 findings, all fixed"}"#;

        let sock_for_client = sock.clone();
        tokio::task::spawn_blocking(move || {
            run_codex_notify(&sock_for_client, session_id, panel_id, Some(payload), None).unwrap();
        })
        .await
        .unwrap();

        let (event, reply) = server.signals().recv().await.expect("signal received");
        let crate::signal::SignalEvent::Turn(sig) = event else {
            panic!("expected a turn signal");
        };
        assert!(reply.is_none(), "codex notify never asks for a reply");
        assert_eq!(sig.session_id, session_id);
        assert_eq!(sig.panel_id, panel_id);
        assert_eq!(sig.kind, TurnKind::Stop);
        assert_eq!(sig.last_message.as_deref(), Some("3 findings, all fixed"));
    }

    /// A completion from a thread codex records as a subagent, or from the
    /// unrecorded title thread, is not the panel's turn: a no-op that never
    /// opens the socket. One from the panel's own thread posts.
    #[tokio::test]
    async fn codex_notify_posts_only_the_panels_own_thread() {
        use crate::agent::codex_home::tests::write_rollout;
        use crate::signal::server::SignalServer;

        let main = "01a19afa-c6fd-77f2-8aed-354a60dafed7";
        let sub = "01a19afb-0471-7dd2-811a-ba579d7520b5";
        let home = tempfile::tempdir().unwrap();
        write_rollout(
            home.path(),
            "2026/11/02",
            main,
            serde_json::json!({ "id": main, "source": "cli" }),
        );
        write_rollout(
            home.path(),
            "2026/11/02",
            sub,
            serde_json::json!({ "id": sub, "parent_thread_id": main, "source": { "subagent": {} } }),
        );
        let payload = |thread: &str| {
            serde_json::json!({ "type": "agent-turn-complete", "thread-id": thread, "last-assistant-message": "391" })
                .to_string()
        };
        for side in [sub, "01a19afa-e139-7dc0-b6a3-2c27b3bc476b"] {
            run_codex_notify(
                Path::new("/nonexistent/caucus.sock"),
                SessionId::new(),
                PanelId::new(),
                Some(&payload(side)),
                Some(home.path()),
            )
            .expect("a side-thread completion must not open the socket");
        }

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("caucus.sock");
        let mut server = SignalServer::bind(&sock).unwrap();
        let panel_id = PanelId::new();
        let home_path = home.path().to_path_buf();
        let own = payload(main);
        tokio::task::spawn_blocking(move || {
            run_codex_notify(
                &sock,
                SessionId::new(),
                panel_id,
                Some(&own),
                Some(&home_path),
            )
            .unwrap();
        })
        .await
        .unwrap();
        let (event, _) = server.signals().recv().await.expect("signal received");
        let crate::signal::SignalEvent::Turn(sig) = event else {
            panic!("expected a turn signal");
        };
        assert_eq!(sig.panel_id, panel_id);
        assert_eq!(sig.last_message.as_deref(), Some("391"));
    }

    /// `run_note` connects, posts, and the server's channel yields the note —
    /// the sub-agent backchannel end to end.
    #[tokio::test]
    async fn run_note_delivers_note_to_server() {
        use crate::signal::server::SignalServer;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("caucus.sock");
        let mut server = SignalServer::bind(&sock).unwrap();

        let session_id = SessionId::new();
        let panel_id = PanelId::new();

        let sock_for_client = sock.clone();
        tokio::task::spawn_blocking(move || {
            run_note(
                &sock_for_client,
                session_id,
                panel_id,
                NoteKind::Artifact,
                "wrote design draft to doc/draft.md".to_string(),
            )
            .unwrap();
        })
        .await
        .unwrap();

        let (event, reply) = server.signals().recv().await.expect("note received");
        let crate::signal::SignalEvent::Note(note) = event else {
            panic!("expected a note");
        };
        assert!(reply.is_none(), "a note never asks for a reply");
        assert_eq!(note.session_id, session_id);
        assert_eq!(note.panel_id, panel_id);
        assert_eq!(note.kind, NoteKind::Artifact);
        assert_eq!(note.body, "wrote design draft to doc/draft.md");
    }

    /// `run` connects, posts, and the server's channel yields the signal.
    #[tokio::test]
    async fn post_run_delivers_signal_to_server() {
        use crate::signal::server::SignalServer;
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("caucus.sock");
        let mut server = SignalServer::bind(&sock).unwrap();

        let session_id = SessionId::new();
        let panel_id = PanelId::new();

        // `run` reads the hook payload from process stdin, which a test
        // cannot redirect cleanly; exercise the same path it does — connect,
        // build a signal, write one JSON line — with an explicit payload.
        let payload = serde_json::json!({ "last_message": "reviewer pass complete" });
        let last_message = extract_last_message(&payload);
        let signal = TurnSignal::now(session_id, panel_id, TurnKind::Stop, last_message, payload);
        let mut line = serde_json::to_string(&signal).unwrap();
        line.push('\n');

        let sock_for_client = sock.clone();
        tokio::task::spawn_blocking(move || {
            let mut stream = std::os::unix::net::UnixStream::connect(&sock_for_client).unwrap();
            stream.write_all(line.as_bytes()).unwrap();
        })
        .await
        .unwrap();

        let (event, _) = server.signals().recv().await.expect("signal received");
        let crate::signal::SignalEvent::Turn(sig) = event else {
            panic!("expected a turn signal");
        };
        assert_eq!(sig.session_id, session_id);
        assert_eq!(sig.panel_id, panel_id);
        assert_eq!(sig.kind, TurnKind::Stop);
        assert_eq!(sig.last_message.as_deref(), Some("reviewer pass complete"));
    }

    /// [`discover_socks`] takes exactly the signal sockets: `caucus-*.sock`,
    /// never the MCP control sockets, never unrelated files — and returns them
    /// sorted.
    /// A claude reads as started from the claude whose `CLAUDE_PID` it was
    /// born with; one born without it, or with its own, from none.
    #[test]
    fn a_claude_names_the_claude_it_was_started_from() {
        let born = |parent: Option<&str>| {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("30").env_remove("CLAUDE_PID");
            if let Some(parent) = parent {
                cmd.env("CLAUDE_PID", parent);
            }
            cmd.spawn().unwrap()
        };
        let mut nested = born(Some("4242"));
        let mut own = born(None);
        let mut itself = std::process::Command::new("/bin/sh")
            .args(["-c", "CLAUDE_PID=$$ exec sleep 30"])
            .env_remove("CLAUDE_PID")
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !birth_env(itself.id()).is_some_and(|env| {
            env.split(|&b| b == 0)
                .any(|var| var.starts_with(b"CLAUDE_PID="))
        }) {
            assert!(
                std::time::Instant::now() < deadline,
                "sh never became sleep"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let started_by = [&nested, &own, &itself].map(|child| claude_of(child.id()).started_by);
        for child in [&mut nested, &mut own, &mut itself] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(
            started_by,
            [
                Some(StartedBy::Claude(4242)),
                Some(StartedBy::NoClaude),
                Some(StartedBy::NoClaude)
            ]
        );
        assert_eq!(claude_of(u32::MAX).started_by, None, "no such process");
    }

    /// An empty birth environment proves nothing about where a claude came
    /// from.
    #[test]
    fn an_empty_birth_environment_is_no_evidence() {
        let mut bare = std::process::Command::new("/bin/sleep")
            .arg("30")
            .env_clear()
            .spawn()
            .unwrap();
        let env = birth_env(bare.id());
        let started_by = claude_of(bare.id()).started_by;
        bare.kill().unwrap();
        bare.wait().unwrap();
        assert_eq!(
            started_by,
            None,
            "{:?}",
            env.map(|env| String::from_utf8_lossy(&env).into_owned())
        );
    }

    fn transcript(lines: &[&str]) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for line in lines {
            write!(file, "{line}").unwrap();
        }
        file
    }

    fn queue(operation: &str) -> String {
        format!(
            "{{\"type\":\"queue-operation\",\"operation\":\"{operation}\",\"timestamp\":\"2026-01-01T00:00:01.000Z\",\"sessionId\":\"s\"}}\n"
        )
    }

    /// Claude's queue at a Stop: what it enqueued less what a turn took in
    /// or drained, a pull back into the input emptying it.
    #[test]
    fn queued_prompts_counts_what_claude_holds() {
        let held = |ops: &[&str]| {
            let lines: Vec<String> = ops.iter().map(|op| queue(op)).collect();
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            read_queue(transcript(&lines).path(), 0, None).map(|view| view.queued)
        };
        assert_eq!(held(&[]), Some(0));
        assert_eq!(held(&["enqueue", "remove"]), Some(0));
        assert_eq!(held(&["enqueue", "enqueue"]), Some(2));
        assert_eq!(held(&["enqueue", "enqueue", "dequeue"]), Some(1));
        assert_eq!(held(&["enqueue", "enqueue", "popAll", "enqueue"]), Some(1));
    }

    /// A record the reader cannot follow counts for nothing and leaves the
    /// rest counted: one it cannot parse, one without a timestamp or with an
    /// operation it does not know, and a take from a queue it sees empty,
    /// which counts no lower than empty.
    #[test]
    fn read_queue_skips_only_a_record_it_cannot_follow() {
        let file = transcript(&[
            &queue("dequeue"),
            &queue("enqueue"),
            "{\"type\":\"queue-operation\",\"operation\":\n",
            "{\"type\":\"queue-operation\",\"operation\":\"enqueue\"}\n",
            &queue("peek"),
            &queue("enqueue"),
        ]);
        assert_eq!(read_queue(file.path(), 0, None).unwrap().queued, 3);
    }

    /// Other records, a record that only quotes the tag, and a line claude
    /// has not finished writing are not queue operations.
    #[test]
    fn queued_prompts_reads_queue_records_only() {
        let file = transcript(&[
            "{\"type\":\"user\",\"message\":\"say \\\"queue-operation\\\"\"}\n",
            &queue("enqueue"),
            "{\"type\":\"queue-operation\",\"operation\":\"dequeue\"",
        ]);
        let view = read_queue(file.path(), 0, None);
        assert_eq!(view.map(|view| view.queued), Some(1));
        let missing = read_queue(Path::new("/nonexistent/t.jsonl"), 0, None);
        assert_eq!(missing, None);
    }

    fn user(prompt_id: &str, source: &str) -> String {
        format!(
            "{{\"type\":\"user\",\"promptId\":\"{prompt_id}\",\"promptSource\":\"{source}\"}}\n"
        )
    }

    fn taken(mode: &str) -> String {
        format!(
            "{{\"type\":\"attachment\",\"attachment\":{{\"type\":\"queued_command\",\"commandMode\":\"{mode}\"}}}}\n"
        )
    }

    /// The submitted prompts in the stopping turn: its own when it was
    /// submitted, not when claude ran it from its queue, and each it took in
    /// from its first record on, a notification it took in aside.
    #[test]
    fn read_queue_counts_the_prompts_in_the_turn() {
        let file = transcript(&[
            &user("p0", "typed"),
            &taken("prompt"),
            &user("p1", "queued"),
            &taken("prompt"),
            &taken("task-notification"),
            &user("p1", "queued"),
            &taken("prompt"),
        ]);
        let taken = |id| read_queue(file.path(), 0, Some(id)).unwrap().taken;
        assert_eq!(taken("p1"), Some(2));
        assert_eq!(taken("p0"), Some(4));
    }

    /// The queue is read from where the running claude started writing,
    /// as its SessionStart hook kept it: an enqueue before that is a killed
    /// process's that a resume goes on writing after. With no offset kept
    /// for the transcript, the whole of it is read.
    #[test]
    fn read_queue_counts_what_the_running_claude_queued() {
        let floors = tempfile::tempdir().unwrap();
        let file = transcript(&[&queue("enqueue")]);
        let resumed = std::fs::metadata(file.path()).unwrap().len();
        let own = std::process::id();
        let start = |source: &str| {
            let mut signal = LifecycleSignal::now(
                SessionId::new(),
                PanelId::new(),
                LifecycleKind::SessionStart {
                    source: source.into(),
                },
                serde_json::json!({ "transcript_path": file.path() }),
            );
            signal.claude = Some(HookClaude {
                pid: own,
                started_by: None,
            });
            note_start(floors.path(), &signal);
        };
        let queued = |pid| {
            let from = floor(floors.path(), pid, file.path());
            read_queue(file.path(), from, None).unwrap().queued
        };
        assert_eq!(queued(own), 1, "no offset kept");
        start("resume");
        assert_eq!(floor(floors.path(), own, file.path()), resumed);
        assert_eq!(queued(own), 0);
        assert_eq!(queued(own + 1), 1, "another claude's offset");
        assert_eq!(floor(floors.path(), own, Path::new("/other.jsonl")), 0);

        std::fs::OpenOptions::new()
            .append(true)
            .open(file.path())
            .and_then(|mut file| std::io::Write::write_all(&mut file, queue("enqueue").as_bytes()))
            .unwrap();
        start("compact");
        assert_eq!(queued(own), 1, "a compaction goes on in the process");
        start("clear");
        assert_eq!(queued(own), 0);
    }

    /// The offset of a claude no longer running goes when another starts.
    #[test]
    fn a_start_drops_the_offsets_of_claudes_gone() {
        let floors = tempfile::tempdir().unwrap();
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let stale = floors.path().join(gone.id().to_string());
        std::fs::write(&stale, b"{}").unwrap();
        let mut signal = LifecycleSignal::now(
            SessionId::new(),
            PanelId::new(),
            LifecycleKind::SessionStart {
                source: "startup".into(),
            },
            serde_json::json!({ "transcript_path": "/t.jsonl" }),
        );
        signal.claude = Some(HookClaude {
            pid: std::process::id(),
            started_by: None,
        });
        note_start(floors.path(), &signal);
        assert!(!stale.exists());
        assert!(floors.path().join(std::process::id().to_string()).exists());
    }

    /// A turn's own prompt counts unless claude ran it from its queue or a
    /// notification opened it: the first of its records to name a source
    /// decides, one not known leaves the count unknown, and none counts it.
    #[test]
    fn read_queue_counts_an_opener_only_for_a_submit_source() {
        let unsourced = "{\"type\":\"user\",\"promptId\":\"p1\"}\n";
        let taken_in = |lines: &[&str]| {
            read_queue(transcript(lines).path(), 0, Some("p1"))
                .unwrap()
                .taken
        };
        for (source, own) in [
            ("typed", Some(1)),
            ("suggestion_accepted", Some(1)),
            ("queued", Some(0)),
            ("system", Some(0)),
            ("a source not known", None),
        ] {
            assert_eq!(taken_in(&[&user("p1", source)]), own, "{source}");
        }
        assert_eq!(taken_in(&[unsourced, &user("p1", "queued")]), Some(0));
        assert_eq!(taken_in(&[unsourced, &taken("prompt")]), Some(2));
    }

    /// A turn whose records the transcript does not hold, or one in which
    /// claude pulled its queue back into the input, tells nothing of what
    /// is in it.
    #[test]
    fn read_queue_cannot_tell_what_an_unseen_or_popped_turn_holds() {
        let file = transcript(&[&user("p1", "typed"), &taken("prompt")]);
        assert_eq!(read_queue(file.path(), 0, Some("p2")).unwrap().taken, None);
        assert_eq!(read_queue(file.path(), 0, None).unwrap().taken, None);

        let popped = transcript(&[&queue("popAll"), &user("p1", "typed"), &queue("popAll")]);
        assert_eq!(
            read_queue(popped.path(), 0, Some("p1")).unwrap().taken,
            None
        );
        let before = transcript(&[&queue("popAll"), &user("p1", "typed")]);
        assert_eq!(
            read_queue(before.path(), 0, Some("p1")).unwrap().taken,
            Some(1)
        );
    }

    /// A submit posts its prompt and turn once, in the kind; past the cap it
    /// goes without its text.
    #[test]
    fn a_prompt_submit_carries_its_prompt_in_the_kind() {
        let mut raw = serde_json::json!({ "prompt": "fix it", "prompt_id": "p1" });
        assert_eq!(
            lifecycle_kind(LifecycleHook::PromptSubmit, &mut raw),
            Some(LifecycleKind::PromptSubmit {
                prompt_id: Some("p1".into()),
                prompt: Some("fix it".into()),
            })
        );
        assert_eq!(raw, serde_json::json!({ "prompt_id": "p1" }));

        let long = "x".repeat(MAX_POSTED_PROMPT_BYTES);
        let mut raw = serde_json::json!({ "prompt": format!("\"{long}") });
        assert_eq!(
            lifecycle_kind(LifecycleHook::PromptSubmit, &mut raw),
            Some(LifecycleKind::PromptSubmit {
                prompt_id: None,
                prompt: None,
            })
        );
        let mut raw = serde_json::json!({ "prompt_id": "p1" });
        assert_eq!(lifecycle_kind(LifecycleHook::PromptSubmit, &mut raw), None);
    }

    #[test]
    fn discover_socks_filters_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "caucus-B2.sock",
            "caucus-A1.sock",
            "caucus-A1-ctl.sock",
            "other.sock",
            "caucus-notes.txt",
        ] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let got = discover_socks(dir.path());
        assert_eq!(
            got,
            vec![
                dir.path().join("caucus-A1.sock"),
                dir.path().join("caucus-B2.sock"),
            ],
            "signal sockets only, sorted; control sockets and strangers excluded"
        );
    }

    /// [`broadcast_unbound`] posts to every live socket in the dir, skips a
    /// dead socket file without failing, and returns the deliver reason the
    /// owning server sends back.
    #[tokio::test]
    async fn broadcast_unbound_reaches_live_servers_and_returns_the_deliver_reason() {
        use crate::signal::server::SignalServer;

        let dir = tempfile::tempdir().unwrap();
        // A dead socket file sorted first: connect fails, must be skipped.
        std::fs::write(dir.path().join("caucus-0dead.sock"), b"").unwrap();
        let sock = dir.path().join("caucus-1live.sock");
        let mut server = SignalServer::bind(&sock).unwrap();

        let signal = UnboundSignal::now(
            TurnKind::Stop,
            Some("turn over".into()),
            serde_json::json!({ "session_id": "conv-x" }),
        );

        // The poster blocks on its reply read; answer from the server side
        // concurrently, as the runtime would.
        let dir_path = dir.path().to_path_buf();
        let poster = tokio::task::spawn_blocking(move || {
            broadcast_unbound(&discover_socks(&dir_path), &signal.clone())
        });
        let (event, reply) = server.signals().recv().await.expect("signal received");
        let crate::signal::SignalEvent::Unbound(sig) = event else {
            panic!("expected an unbound signal");
        };
        assert_eq!(sig.claude_session_id.as_deref(), Some("conv-x"));
        reply
            .expect("unbound signals always carry a reply slot")
            .send(crate::signal::StopDirective::Deliver {
                reason: "round 3 complete".into(),
            })
            .expect("server holds the receiver");

        let reason = poster.await.unwrap();
        assert_eq!(
            reason.as_deref(),
            Some("round 3 complete"),
            "the owning server's deliver reason comes back to the poster"
        );
    }

    /// Write `reply` to one end of a socket pair, signal end-of-input, and run
    /// [`read_deliver_reason`] on the other end.
    ///
    /// The write side is half-closed with `shutdown(Write)` — a graceful EOF —
    /// rather than a full `drop(writer)`. A `drop` here races the reader on
    /// macOS AF_UNIX, which can discard buffered bytes the reader has not yet
    /// consumed when the sender fully closes, so the reader sees EOF with no
    /// data and a deliver reply reads as `None`. `shutdown(Write)` sends the
    /// EOF while the fd stays open, so the reader reliably observes the
    /// buffered reply then EOF on every platform. Production never hits the
    /// race: the server keeps the connection open after replying
    /// (`signal::server`), so it never close-races the client.
    fn deliver_reason_for(reply: &[u8]) -> Option<String> {
        use std::io::Write as _;
        let (mut writer, reader) = UnixStream::pair().unwrap();
        writer.write_all(reply).unwrap();
        writer.shutdown(std::net::Shutdown::Write).unwrap();
        let out = read_deliver_reason(reader);
        drop(writer);
        out
    }

    /// The client fail-open matrix (`docs/design.md` §7.6): only a well-formed
    /// deliver reply injects anything; allow, garbage, and an unknown action
    /// all print nothing. The deliver case has no trailing newline — a reply
    /// finished by EOF is still judged.
    #[test]
    fn read_deliver_reason_fail_open_matrix() {
        assert_eq!(
            deliver_reason_for(br#"{"action":"deliver","reason":"round done"}"#).as_deref(),
            Some("round done"),
            "a deliver reply carries its reason"
        );
        assert_eq!(
            deliver_reason_for(b"{\"action\":\"allow\"}\n"),
            None,
            "an explicit allow injects nothing"
        );
        assert_eq!(
            deliver_reason_for(b"not json\n"),
            None,
            "garbage injects nothing"
        );
        assert_eq!(
            deliver_reason_for(b"{\"action\":\"reticulate\"}\n"),
            None,
            "an unknown action injects nothing"
        );
        assert_eq!(
            deliver_reason_for(b""),
            None,
            "EOF with no reply injects nothing"
        );
    }

    /// A server that never answers is cut off by the client's read timeout —
    /// the hook exits open rather than wedging the main worker's turn. Takes
    /// [`HOOK_REPLY_READ_TIMEOUT`] (2.5s) of real time by design.
    #[test]
    fn read_deliver_reason_times_out_to_allow() {
        let (writer, reader) = UnixStream::pair().unwrap();
        let started = std::time::Instant::now();
        assert_eq!(read_deliver_reason(reader), None);
        // The read must *wait out* the timeout rather than failing open early —
        // a wedged server has to cost the full budget, not a few milliseconds.
        // `read_deliver_reason` retries on EINTR, so a signal landing mid-read
        // (which is why this once flaked at ~119 ms under CI's subprocess load)
        // no longer short-circuits it; the wait ends only on the real
        // `SO_RCVTIMEO` expiry. The small margin covers just kernel timer
        // granularity on that final expiry, while still proving a multi-second
        // wait — a regression that mis-handled EINTR would return in ~100 ms and
        // trip this assertion.
        let waited = started.elapsed();
        assert!(
            waited >= HOOK_REPLY_READ_TIMEOUT - Duration::from_millis(50),
            "the read must wait out the timeout before failing open, waited {waited:?}"
        );
        drop(writer);
    }
}
