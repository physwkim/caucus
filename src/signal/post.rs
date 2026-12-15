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
//! is that program's body — it posts the *same* `Stop` [`TurnSignal`]. A codex
//! panel is in Screen mode, so that Stop changes no turn (`docs/design.md`
//! §7.11).

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::session::id::{PanelId, SendId, SessionId};

use super::MAX_REPLY_LINE_BYTES;
use super::{
    AgentNote, CompactTrigger, HookClaude, LifecycleKind, LifecycleSignal, NoteKind, SignalReply,
    StartedBy, TurnKind, TurnSignal, UnboundKind, UnboundSignal,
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
    fired_ns: u64,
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
    signal.fired_ns = Some(fired_ns);
    signal.wants_reply = wants_reply;
    signal.claude = hook_claude();
    if let Some(path) = signal.transcript_path.as_deref() {
        signal.sends_taken = sends_taken(path);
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
pub(crate) fn run_discover(kind: TurnKind, fired_ns: u64) -> Result<()> {
    let raw_hook_payload = read_payload()?;
    let last_message = extract_last_message(&raw_hook_payload);
    let mut signal = UnboundSignal::now(UnboundKind::Turn(kind), last_message, raw_hook_payload);
    signal.fired_ns = Some(fired_ns);
    if let Some(path) = signal.transcript_path.as_deref() {
        signal.sends_taken = sends_taken(path);
    }
    if let Some(reason) = broadcast_unbound(&unbound_socks(), &signal) {
        println!(
            "{}",
            serde_json::json!({ "decision": "block", "reason": reason })
        );
    }
    Ok(())
}

/// Run `caucus signal post --discover --kind prompt-submit`: the submit,
/// without the prompt's text, to every socket [`run_discover`] posts a Stop
/// to. It counts for the panel whose conversation it names
/// ([`post_unbound`]).
pub(crate) fn run_discover_submit(fired_ns: u64) -> Result<()> {
    let mut raw = read_payload()?;
    let Some(LifecycleKind::PromptSubmit { prompt_id, sends }) =
        lifecycle_kind(LifecycleHook::PromptSubmit, &mut raw)
    else {
        return Ok(());
    };
    let kind = UnboundKind::PromptSubmit { prompt_id, sends };
    let mut signal = UnboundSignal::now(kind, None, raw);
    signal.fired_ns = Some(fired_ns);
    post_unbound(unbound_socks(), &signal, SUBMIT_POST_LIMIT);
    Ok(())
}

/// Longest an env-less prompt submit holds its claude: the hook fires in
/// every Claude Code session on the machine, caucus panels or not.
const SUBMIT_POST_LIMIT: Duration = Duration::from_millis(200);

/// Write `signal` to every socket in `socks` at once and wait for each
/// server's answer, which it sends once its caucus has taken the signal, so
/// the owner's submit is taken before a Stop the same claude posts next. All
/// of it within `limit`: a post runs on a thread of its own that the process
/// does not wait for past it, as neither a connect nor a write to a stalled
/// server can be timed, and one such server holds up no other.
fn post_unbound(socks: Vec<std::path::PathBuf>, signal: &UnboundSignal, limit: Duration) {
    use std::io::{Read, Write};
    let deadline = std::time::Instant::now() + limit;
    let Ok(mut line) = serde_json::to_string(signal) else {
        return;
    };
    line.push('\n');
    let line = std::sync::Arc::new(line);
    let (done, answered) = std::sync::mpsc::channel();
    for sock in &socks {
        let (sock, line, done) = (sock.clone(), line.clone(), done.clone());
        std::thread::spawn(move || {
            if let Ok(mut stream) = UnixStream::connect(&sock) {
                let _ = stream.set_write_timeout(Some(limit));
                let _ = stream.set_read_timeout(Some(limit));
                if stream.write_all(line.as_bytes()).is_ok() {
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let mut answer = [0u8; 256];
                    while matches!(stream.read(&mut answer), Ok(n) if n > 0 && !answer[..n].contains(&b'\n'))
                    {
                    }
                }
            }
            let _ = done.send(());
        });
    }
    for _ in &socks {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if answered.recv_timeout(left).is_err() {
            return;
        }
    }
}

/// The Claude hook payload on stdin; not JSON reads as `null`.
fn read_payload() -> Result<serde_json::Value> {
    let mut payload_text = String::new();
    std::io::stdin()
        .read_to_string(&mut payload_text)
        .context("read Claude hook payload from stdin")?;
    Ok(serde_json::from_str(payload_text.trim()).unwrap_or(serde_json::Value::Null))
}

/// Every caucus signal socket in the temp dir, and this machine's host
/// daemon's.
fn unbound_socks() -> Vec<std::path::PathBuf> {
    let mut socks = discover_socks(&std::env::temp_dir());
    socks.extend(
        crate::host::HostPaths::resolve(None, None, None)
            .ok()
            .map(|paths| paths.signal_sock),
    );
    socks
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

/// Run `caucus signal post --kind post-compact|session-start|prompt-submit` —
/// post one [`LifecycleSignal`] from a Claude Code `PostCompact` /
/// `SessionStart` / `UserPromptSubmit` hook.
///
/// Reads the hook payload from stdin like [`run`] and lifts the discriminating
/// field out of it: `trigger` (`manual` / `auto`) for `PostCompact`, `source`
/// (`startup` / `resume` / `clear` / `compact`) for `SessionStart`, the send
/// ids in the prompt and its `prompt_id` for `UserPromptSubmit`. A payload whose field is absent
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
    fired_ns: u64,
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
    signal.fired_ns = Some(fired_ns);
    signal.claude = hook_claude();
    send_line(sock_path, &signal)
}

/// The lifecycle event `hook` reports in its payload `raw`, or `None` when
/// the payload names none. A submitted prompt leaves `raw` for the ids of
/// the sends it holds: the line carries no prompt text.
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
            let sends = prompt.as_str().map_or_else(Vec::new, super::send_ids);
            LifecycleKind::PromptSubmit { prompt_id, sends }
        }
    };
    Some(kind)
}

/// The caucus sends claude took into a turn of the conversation whose
/// transcript is at `path`: the markers in its prompts — the text of a
/// `user` record, not a tool's result — and in the queued prompts it took in
/// mid-turn, which it records as `queued_command` attachments and in no
/// `user` record. A queued prompt is in neither until claude takes it.
/// Every id seen is a send taken, however old, so the whole transcript is
/// read; a line this cannot read is skipped. Empty when the transcript
/// cannot be read.
pub(crate) fn sends_taken(path: &Path) -> Vec<SendId> {
    use std::io::BufRead;
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut transcript = std::io::BufReader::new(file);
    let mut line = Vec::new();
    let mut taken = std::collections::BTreeSet::new();
    loop {
        line.clear();
        if !matches!(transcript.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            return taken.into_iter().collect();
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        if !super::mentions_sends(text) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(text) else {
            continue;
        };
        let prompt = match record.get("type").and_then(serde_json::Value::as_str) {
            Some("user") => record.get("message").and_then(|m| m.get("content")),
            Some("attachment") => record
                .get("attachment")
                .filter(|a| {
                    a.get("type").and_then(serde_json::Value::as_str) == Some("queued_command")
                })
                .and_then(|a| a.get("prompt")),
            _ => None,
        };
        for text in prompt.into_iter().flat_map(prompt_texts) {
            taken.extend(super::send_ids(text));
        }
    }
}

/// The text of a prompt as a transcript record holds it: one string, or
/// blocks of which only the `text` ones are the prompt's.
fn prompt_texts(prompt: &serde_json::Value) -> Vec<&str> {
    match prompt {
        serde_json::Value::String(text) => vec![text],
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text")?.as_str())
            .collect(),
        _ => Vec::new(),
    }
}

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

/// Whether this machine can read the environment the process `pid` was
/// started with, as [`claude_of`] reads a claude's. What it reads may be
/// empty while `pid` is between its fork and its exec.
pub(crate) fn birth_env_readable(pid: u32) -> bool {
    birth_env(pid).is_some()
}

/// The oldest Claude Code known to set `CLAUDE_PID` for its hooks.
const CLAUDE_PID_SINCE: [u32; 3] = [2, 1, 246];

/// Longest wait for `claude --version`.
const VERSION_PROBE_LIMIT: Duration = Duration::from_secs(10);

/// Whether a claude this machine starts proves its hook signals
/// (`docs/design.md` §7.10): a process's birth environment is readable here,
/// and the `claude` on `PATH` sets `CLAUDE_PID`. Probed once per process.
pub(crate) fn claude_proof() -> Result<(), String> {
    static PROOF: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    PROOF
        .get_or_init(|| {
            if !birth_env_readable(std::process::id()) {
                return Err("this machine cannot read a process's birth environment".into());
            }
            claude_sets_pid(&claude_version()?)
        })
        .clone()
}

/// Whether `claude --version`'s answer names a Claude Code that sets
/// `CLAUDE_PID`.
fn claude_sets_pid(answer: &str) -> Result<(), String> {
    let version: Option<Vec<u32>> = answer
        .split_whitespace()
        .next()
        .map(|v| v.split('.').map(|n| n.parse().ok()).collect())
        .and_then(|v: Option<Vec<u32>>| v.filter(|v| v.len() == 3));
    match version {
        Some(v) if v.as_slice() >= CLAUDE_PID_SINCE.as_slice() => Ok(()),
        Some(v) => Err(format!(
            "claude {} predates {}, which sets CLAUDE_PID",
            v.iter().map(u32::to_string).collect::<Vec<_>>().join("."),
            CLAUDE_PID_SINCE.map(|n| n.to_string()).join(".")
        )),
        None => Err(format!("cannot read a claude version from {answer:?}")),
    }
}

fn claude_version() -> Result<String, String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("claude")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("cannot run claude --version: {err}"))?;
    let deadline = std::time::Instant::now() + VERSION_PROBE_LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("claude --version did not answer".into());
            }
        }
    }
    let mut answer = String::new();
    child
        .stdout
        .take()
        .map(|mut out| out.read_to_string(&mut answer))
        .transpose()
        .map_err(|err| format!("cannot read claude --version: {err}"))?;
    Ok(answer)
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
/// hook posts; a codex panel is in Screen mode, so it changes no turn. Any other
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

    /// A Claude Code at or past the first to set `CLAUDE_PID` proves its
    /// hooks; an older one, or an answer naming no version, does not.
    #[test]
    fn only_a_claude_that_sets_its_pid_proves_its_hooks() {
        for (answer, proves) in [
            ("2.1.246 (Claude Code)\n", true),
            ("2.1.334 (Claude Code)", true),
            ("2.2.0", true),
            ("2.1.245 (Claude Code)", false),
            ("1.9.999", false),
            ("Claude Code", false),
            ("", false),
        ] {
            assert_eq!(claude_sets_pid(answer).is_ok(), proves, "{answer:?}");
        }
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

    /// Claude 2.1.346's transcript records of the prompts it took, trimmed
    /// to their shape, holding the sends `id(n)`: a typed prompt (1); a
    /// prompt queued during a turn and taken into it — its enqueue, its
    /// removal, its `queued_command` attachment, the request it rode — (2);
    /// one claude ran as a turn after the queue held it (3); one still
    /// queued (4); a tool's result quoting a marker (5); a prompt in text
    /// blocks (6) beside an image; a line cut short (7).
    fn took(id: impl Fn(usize) -> String) -> Vec<String> {
        let line = |record: serde_json::Value| format!("{record}\n");
        let prompt = |n, text: &str| format!("{text}\n[caucus send {}]", id(n));
        vec![
            line(serde_json::json!({
                "type": "user", "promptId": "p1", "promptSource": "typed",
                "message": { "role": "user", "content": prompt(1, "Run the tests.") },
            })),
            line(serde_json::json!({
                "type": "queue-operation", "operation": "enqueue",
                "timestamp": "2026-12-14T15:25:21.560Z", "content": prompt(2, "Also lint."),
            })),
            line(serde_json::json!({
                "type": "queue-operation", "operation": "remove", "reason": "absorbed_mid_turn",
                "timestamp": "2026-12-14T15:25:23.658Z", "content": prompt(2, "Also lint."),
            })),
            line(serde_json::json!({
                "type": "user", "promptId": "p1",
                "message": { "role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "t1",
                    "content": format!("echo {}", prompt(5, "quoted")),
                }]},
            })),
            line(serde_json::json!({
                "type": "attachment",
                "attachment": {
                    "type": "queued_command", "prompt": prompt(2, "Also lint."),
                    "commandMode": "prompt", "humanTurn": true,
                },
            })),
            line(serde_json::json!({
                "type": "api-request-blob",
                "message": { "role": "user", "content": [{
                    "type": "text",
                    "text": format!("The user sent a new message while you were working:\n{}", prompt(2, "Also lint.")),
                }]},
            })),
            line(serde_json::json!({
                "type": "queue-operation", "operation": "enqueue",
                "timestamp": "2026-12-14T15:25:33.978Z", "content": prompt(3, "Then the docs."),
            })),
            line(serde_json::json!({
                "type": "queue-operation", "operation": "dequeue",
                "timestamp": "2026-12-14T15:25:46.834Z",
            })),
            line(serde_json::json!({
                "type": "user", "promptId": "p2", "promptSource": "queued",
                "message": { "role": "user", "content": prompt(3, "Then the docs.") },
            })),
            line(serde_json::json!({
                "type": "queue-operation", "operation": "enqueue",
                "timestamp": "2026-12-14T15:26:00.000Z", "content": prompt(4, "And the changelog."),
            })),
            line(serde_json::json!({
                "type": "user", "promptId": "p3", "promptSource": "typed",
                "message": { "role": "user", "content": [
                    { "type": "image", "source": { "type": "base64", "data": "" } },
                    { "type": "text", "text": prompt(6, "Look at this.") },
                ]},
            })),
            format!(
                "{{\"type\":\"user\",\"message\":{{\"content\":\"{}",
                prompt(7, "cut")
            ),
        ]
    }

    /// The sends claude took are the markers in the prompts it ran and the
    /// queued prompts it took mid-turn; a queued prompt is not taken until
    /// then, and a marker anywhere else is no send claude took.
    #[test]
    fn sends_taken_reads_the_prompts_claude_ran() {
        let ids: Vec<SendId> = (0..8).map(|_| SendId::new()).collect();
        let lines = took(|n| ids[n].to_string());
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let taken: std::collections::BTreeSet<SendId> =
            sends_taken(transcript(&lines).path()).into_iter().collect();
        assert_eq!(taken, [ids[1], ids[2], ids[3], ids[6]].into());

        assert!(sends_taken(Path::new("/nonexistent/t.jsonl")).is_empty());
    }

    /// A submit posts the ids of the sends its prompt holds, as claude
    /// 2.1.346 submitted them: pastes one Enter submitted, a long paste
    /// wrapped in tags, text typed after a paste and left before it. The
    /// prompt's text is not posted; a prompt without a marker holds none.
    #[test]
    fn a_prompt_submit_posts_the_ids_of_its_sends() {
        let ids: Vec<SendId> = (0..3).map(|_| SendId::new()).collect();
        let marker = |n: usize| format!("[caucus send {}]", ids[n]);
        let long: String = (0..60).map(|n| format!("line {n} of filler\n")).collect();
        let cases = [
            (
                format!(
                    "Reply with exactly: a\n{}Reply with exactly: b\n{}\nignore this line\n{}",
                    marker(0),
                    marker(1),
                    marker(2)
                ),
                vec![ids[0], ids[1], ids[2]],
            ),
            (
                format!(
                    "\n\n<pasted_content id=\"2415\">\nReply with exactly: c\n{long}{}\n</pasted_content id=\"2415\">\n",
                    marker(0)
                ),
                vec![ids[0]],
            ),
            (
                format!("Reply: d\n{} and also say hi", marker(1)),
                vec![ids[1]],
            ),
            (
                format!("leftover words Reply: e\n{}", marker(2)),
                vec![ids[2]],
            ),
            ("fix it [caucus send nonsense]".into(), vec![]),
        ];
        for (prompt, sends) in cases {
            let mut raw = serde_json::json!({ "prompt": prompt, "prompt_id": "p1" });
            assert_eq!(
                lifecycle_kind(LifecycleHook::PromptSubmit, &mut raw),
                Some(LifecycleKind::PromptSubmit {
                    prompt_id: Some("p1".into()),
                    sends,
                })
            );
            assert_eq!(raw, serde_json::json!({ "prompt_id": "p1" }));
        }
        let mut raw = serde_json::json!({ "prompt_id": "p1" });
        assert_eq!(lifecycle_kind(LifecycleHook::PromptSubmit, &mut raw), None);
    }

    /// A marked text gives its id back.
    #[test]
    fn a_marked_text_names_its_send() {
        let id = SendId::new();
        assert_eq!(
            crate::signal::send_ids(&crate::signal::marked("go", id)),
            [id]
        );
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

    /// An env-less submit waits for each server's answer, so the owner has
    /// taken it before the post returns, but never past its limit: not for a
    /// server that takes the line and never answers, and not, for the others,
    /// on one that never even takes it.
    #[test]
    fn a_submit_post_waits_for_each_ack_within_its_limit() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let serve = |name: &str, answer_after: Option<Duration>| {
            let listener = UnixListener::bind(dir.path().join(name)).unwrap();
            let (got, line) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream);
                let mut text = String::new();
                reader.read_line(&mut text).unwrap();
                got.send(text).unwrap();
                let Some(after) = answer_after else {
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                };
                std::thread::sleep(after);
                let _ = reader.get_mut().write_all(b"{\"action\":\"allow\"}\n");
            });
            (dir.path().join(name), line)
        };
        let submit = |payload| {
            let kind = UnboundKind::PromptSubmit {
                prompt_id: Some("p1".into()),
                sends: Vec::new(),
            };
            UnboundSignal::now(kind, None, payload)
        };
        let signal = submit(serde_json::json!({ "session_id": "conv-x" }));

        let (owner, line) = serve("caucus-owner.sock", Some(Duration::from_millis(80)));
        let started = std::time::Instant::now();
        post_unbound(vec![owner], &signal, Duration::from_secs(5));
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(80),
            "not waited for: {took:?}"
        );
        assert!(took < Duration::from_secs(1), "{took:?}");
        let text = line.try_recv().expect("taken before the post returned");
        assert!(matches!(
            crate::signal::server::ingest(&text).unwrap(),
            crate::signal::SignalEvent::Unbound(sig) if sig.kind == signal.kind
        ));

        let (silent, line) = serve("caucus-silent.sock", None);
        let started = std::time::Instant::now();
        post_unbound(vec![silent], &signal, Duration::from_millis(150));
        let took = started.elapsed();
        assert!(took < Duration::from_secs(1), "past its limit: {took:?}");
        line.recv_timeout(Duration::from_secs(5)).unwrap();

        let stalled = dir.path().join("caucus-0stalled.sock");
        let _never_accepted = UnixListener::bind(&stalled).unwrap();
        let (owner, line) = serve("caucus-1owner.sock", Some(Duration::ZERO));
        let big = submit(serde_json::json!({ "pad": "x".repeat(8 << 20) }));
        let started = std::time::Instant::now();
        post_unbound(vec![stalled, owner], &big, Duration::from_millis(200));
        let took = started.elapsed();
        assert!(took < Duration::from_secs(1), "past its limit: {took:?}");
        line.recv_timeout(Duration::from_secs(5))
            .expect("the stalled server held up the owner");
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
            UnboundKind::Turn(TurnKind::Stop),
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
