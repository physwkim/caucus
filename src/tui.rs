//! Full-screen multiplexer TUI runner (`docs/design.md` §0 #2, §1).
//!
//! Owns the crossterm terminal lifecycle and the ratatui event loop:
//!
//! 1. enter raw mode + the alternate screen behind a `TerminalGuard` that
//!    restores the terminal on *any* exit path, including a panic;
//! 2. build the [`Multiplexer`], spawn the main worker panel (+ any `--roles`);
//! 3. loop: receive crossterm input from the stdin reader thread → route via
//!    `input/`; drain each panel's PTY via `panel pump`; ingest turn signals;
//!    redraw on a ~60 Hz tick;
//! 4. on quit, kill every panel and restore the terminal.
//!
//! Not a tty? [`run`] fails cleanly with a message rather than panicking, so
//! `caucus` is safe to invoke from a non-interactive context.

use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect as TuiRect;
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use tracing::warn;

use crate::config::Config;
use crate::panel::PanelState;
use crate::render::{self, Rect};
use crate::role::spec::AgentCli;
use crate::session::record::{PanelRecord, SessionRecord};
use crate::session::state::Session;
use crate::session::{LaunchMode, Multiplexer};

mod loop_prof;

/// Event-loop redraw period — ~60 Hz. Paces the *fastest* redraw and the
/// render-signature check; within a tick a frame is painted only when the
/// signature changed (see [`Multiplexer::render_signature`]).
const TICK: Duration = Duration::from_millis(16);

/// Safety-net repaint interval for the dirty-gated draw. Even when the render
/// signature is unchanged, the screen is repainted at least this often, so any
/// draw input not modelled by the signature (e.g. a no-op-interior resize)
/// degrades to at most this much staleness rather than a frozen frame.
const FORCED_REDRAW_INTERVAL: Duration = Duration::from_secs(1);

/// Slept by the stdin reader thread after a terminal-I/O error before
/// retrying, so a persistently failing terminal cannot hot-spin that thread
/// (a failing `read` returns immediately). Terminal I/O errors are *always*
/// treated as transient (see [`spawn_input_reader`]), so this backoff is the
/// only thing pacing the retry while a display wake or a monitor/DPI switch
/// has the terminal briefly unavailable — the session itself is never ended
/// by such an error.
const TERMINAL_ERROR_BACKOFF: Duration = Duration::from_millis(10);

/// How long the controlling terminal must stay unreachable after a `SIGHUP`
/// before the session is torn down. A genuine hangup never recovers, so the
/// window only delays a real shutdown by ~1 s (the window is closed — nobody is
/// watching); a spurious `SIGHUP` recovers on the very first probe and never
/// reaches this. See [`spawn_hangup_listener`] / [`controlling_terminal_alive`].
const HANGUP_CONFIRM_WINDOW: Duration = Duration::from_millis(1000);

/// Spawn a task that sets `hangup` on every `SIGHUP` (window closed, parent
/// process exited, SSH dropped — *or* a terminal emulator that delivers a
/// `SIGHUP` across a macOS display wake while its window is still open).
///
/// `SIGHUP` is treated as a *trigger to verify*, not an authoritative verdict.
/// The earlier design keyed shutdown directly off `SIGHUP` on the premise that
/// a display wake delivers only `SIGWINCH`, never `SIGHUP`. That premise does
/// not hold for WezTerm on macOS: it fires a real `SIGHUP` when the display
/// powers back on, and trusting it tore down a live session (clean exit to the
/// shell) — the same false-positive class as the old error-count give-up
/// heuristic, just via a different signal. The loop instead confirms the
/// terminal is genuinely gone (see [`controlling_terminal_alive`]) before
/// ending through the orderly [`Multiplexer::shutdown`] path.
///
/// The flag is set (not consumed) here and `swap`-cleared by the loop, so
/// several coalesced `SIGHUP`s collapse into one verification pass and each
/// later wake re-arms it.
#[cfg(unix)]
fn spawn_hangup_listener(hangup: Arc<AtomicBool>) {
    use tokio::signal::unix::{SignalKind, signal};
    tokio::spawn(async move {
        let Ok(mut hup) = signal(SignalKind::hangup()) else {
            return;
        };
        while hup.recv().await.is_some() {
            hangup.store(true, Ordering::SeqCst);
        }
    });
}

/// Non-unix stub: there is no `SIGHUP`, so the hangup path never arms.
#[cfg(not(unix))]
fn spawn_hangup_listener(_hangup: Arc<AtomicBool>) {}

/// Whether this process still has a controlling terminal.
///
/// `open("/dev/tty")` succeeds iff the process has a controlling terminal; a
/// genuine hangup (window closed, parent exited, SSH dropped) makes the kernel
/// revoke it, after which the open fails (`ENXIO`). A spurious `SIGHUP` —
/// WezTerm delivering one across a macOS display wake while the window is still
/// open — leaves `/dev/tty` openable, so this cleanly tells the two apart.
/// `EINTR` from a concurrent `SIGWINCH` (the same display event also resizes the
/// window) is retried, so a signal storm is never mistaken for terminal loss.
/// The handle is dropped immediately; the probe neither reads nor writes, and
/// `/dev/tty` only ever refers to the *existing* controlling terminal, so it
/// cannot acquire or change one.
#[cfg(unix)]
fn controlling_terminal_alive() -> bool {
    use std::io::ErrorKind;
    for _ in 0..16 {
        match std::fs::OpenOptions::new().read(true).open("/dev/tty") {
            Ok(_) => return true,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    // Persistent `EINTR` means signals are storming, not that the terminal is
    // gone — treat as alive and let a later probe settle it.
    true
}

/// Non-unix stub: the hangup path never runs, so liveness is moot.
#[cfg(not(unix))]
fn controlling_terminal_alive() -> bool {
    true
}

/// What the event loop should do about a pending `SIGHUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HangupAction {
    /// Terminal is still live — the `SIGHUP` was spurious; clear the suspicion
    /// and keep the session running.
    Survive,
    /// Terminal has been unreachable for the whole confirm window — a genuine
    /// hangup; end the session through the orderly shutdown path.
    Confirm,
    /// Terminal is currently unreachable but still within the window — keep
    /// probing on the next tick.
    Wait,
}

/// Classify a pending hangup. A live terminal always wins (`Survive`) so a
/// spurious `SIGHUP` can never end the session; a terminal that stays
/// unreachable for `window` is a genuine hangup (`Confirm`). Pure so the
/// boundary behaviour is unit-tested without a real terminal.
fn hangup_verdict(
    terminal_alive: bool,
    suspect_elapsed: Duration,
    window: Duration,
) -> HangupAction {
    if terminal_alive {
        HangupAction::Survive
    } else if suspect_elapsed >= window {
        HangupAction::Confirm
    } else {
        HangupAction::Wait
    }
}

/// Spawn the dedicated stdin reader thread and return its event channel.
///
/// The event loop must never touch terminal input directly: crossterm treats
/// a stdin EOF (the pty master closed under us — e.g. `tmux kill-server`) as
/// "no data yet" and busy-loops *inside* `event::poll` without ever
/// returning, which wedges whatever thread called it at 100% CPU. Confining
/// the read to its own thread makes the loop's pacing the loop's own —
/// whatever state the terminal is in, ticks keep running, so the
/// hangup/orphan checks can still end the session in bounded time (the
/// wedged reader thread dies with the process).
///
/// The thread forwards `event::read()` results as-is; on a read `Err` it
/// backs off [`TERMINAL_ERROR_BACKOFF`] (transient wake/DPI-switch glitches,
/// absorbed exactly as the loop always has) and keeps reading. It exits only
/// when the receiver is gone. If the thread cannot be spawned at all, the
/// returned channel reads as disconnected and the loop shuts down orderly.
fn spawn_input_reader() -> mpsc::Receiver<std::io::Result<Event>> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("stdin-events".into())
        .spawn(move || {
            loop {
                let result = event::read();
                let errored = result.is_err();
                if tx.send(result).is_err() {
                    return;
                }
                if errored {
                    std::thread::sleep(TERMINAL_ERROR_BACKOFF);
                }
            }
        });
    if let Err(e) = spawned {
        warn!(error = %e, "failed to spawn the stdin reader thread");
    }
    rx
}

/// Current parent pid; the non-unix stub never reads as orphaned.
#[cfg(unix)]
fn parent_pid() -> u32 {
    std::os::unix::process::parent_id()
}
#[cfg(not(unix))]
fn parent_pid() -> u32 {
    u32::MAX
}

/// Whether the hosting process is gone: caucus started under a live parent
/// (shell, tmux server, terminal emulator) and has since been reparented to
/// init. This is the death signal the `SIGHUP` machinery cannot see when
/// caucus is its pty's *session leader* — tmux runs each pane command as the
/// session leader of the pane's pty, and a pty is only revoked when its
/// session leader exits, so after `tmux kill-server` the `/dev/tty` probe
/// keeps succeeding forever while crossterm silently busy-loops on the
/// stdin EOF (100% CPU, no error surfaced, panels left running headless).
/// Reparenting is decisive the other way too: a *detached* tmux keeps its
/// panes parented to the live server, so detach never reads as orphaned.
/// A process legitimately started under init (`initial_ppid == 1`) can never
/// trip this. (On Linux a subreaper may adopt orphans instead of init; there
/// this check simply never fires, which is the pre-existing behaviour.)
fn orphaned(initial_ppid: u32, current_ppid: u32) -> bool {
    current_ppid == 1 && initial_ppid != 1
}

/// Install file logging at `<repo>/.caucus/caucus.log` plus a panic hook that
/// records panics there too. This is the *only* place caucus installs a tracing
/// subscriber — without it every `warn!`/`error!` in the event loop (terminal
/// I/O errors, `SIGHUP` classification) goes nowhere, and a panic raised inside
/// the alternate screen is lost to the cleared scrollback. Idempotent and
/// best-effort: a second call or any setup failure is a silent no-op and never
/// blocks the TUI from starting. `RUST_LOG` overrides the default filter.
fn init_logging(repo: &std::path::Path) {
    use tracing_subscriber::{EnvFilter, fmt};
    let dir = repo.join(".caucus");
    let _ = std::fs::create_dir_all(&dir);
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("caucus.log"))
    else {
        return;
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("caucus=info"));
    let installed = fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .with_env_filter(filter)
        .try_init()
        .is_ok();
    if installed {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let backtrace = std::backtrace::Backtrace::force_capture();
            tracing::error!(panic = %info, %backtrace, "caucus panicked");
            default(info);
        }));
    }
}

/// RAII guard that restores the terminal: leaves the alternate screen and
/// disables raw mode on drop, so caucus never leaves the user's terminal in
/// a broken state — even if the event loop panics.
struct TerminalGuard {
    /// Whether this guard enabled mouse capture, so `Drop` disables exactly what
    /// `enter` enabled — never emitting a `DisableMouseCapture` that the host
    /// never saw enabled.
    mouse: bool,
}

impl TerminalGuard {
    /// Enter raw mode + the alternate screen, and enable bracketed paste so the
    /// host terminal hands a paste to caucus as one [`Event::Paste`] burst
    /// rather than streaming it key-by-key (which would submit at every embedded
    /// newline — see [`Multiplexer::handle_paste`]).
    ///
    /// When `mouse` is set (`[settings] mouse = true`; off by default), also
    /// capture the mouse so the scroll wheel reaches caucus
    /// ([`Multiplexer::handle_mouse`]). Capture suppresses the terminal's native
    /// drag-to-select, so the default leaves it off to keep native copy working.
    fn enter(mouse: bool) -> Result<Self> {
        enable_raw_mode().context("enable raw mode")?;
        crossterm::execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)
            .context("enter alternate screen")?;
        if mouse {
            crossterm::execute!(io::stdout(), EnableMouseCapture)
                .context("enable mouse capture")?;
        }
        Ok(Self { mouse })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Best-effort restore in reverse order of `enter`: nothing useful to do
        // if these fail during teardown, and a panic-in-drop would mask the
        // original error.
        if self.mouse {
            let _ = crossterm::execute!(io::stdout(), DisableMouseCapture);
        }
        let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

/// Launch the multiplexer TUI in the git repo at `repo`, starting a main
/// worker panel plus one panel per entry of `roles`. `main_cli` selects the
/// main worker's backend (`None` → the default claude main worker). `topic` is
/// the session's human label for `caucus sessions`; `None` falls back to
/// `default_topic`.
///
/// Fails cleanly (no panic) when stdout is not a terminal.
pub fn run(
    repo: &std::path::Path,
    roles: &[String],
    roles_file: Option<&std::path::Path>,
    sock: Option<&std::path::Path>,
    main_cli: Option<AgentCli>,
    prefix: Option<char>,
    topic: Option<String>,
) -> Result<()> {
    init_logging(repo);
    require_tty()?;
    let config =
        Config::load_with_roles_file(repo, roles_file).context("load caucus configuration")?;
    // Explicit --prefix/CAUCUS_PREFIX > `[settings] prefix` > the tmux-aware
    // default. After `init_logging` so a dodge lands in caucus.log.
    let prefix = crate::input::effective_prefix(prefix, config.settings.prefix);
    let topic = topic.unwrap_or_else(|| default_topic(repo));
    let mut session = Session::new(topic, repo.to_path_buf());
    session.control_sock = sock.map(std::path::Path::to_path_buf);
    let roles = roles.to_vec();

    // A multi-thread runtime: the signal server and worktree cleanup queue
    // run as tokio tasks alongside the (blocking) event loop.
    let runtime = tokio::runtime::Runtime::new().context("start tokio runtime")?;
    runtime.block_on(async move {
        let (_guard, terminal, mut mux, signal, control) =
            setup(config, session, prefix, LaunchMode::Fresh)?;
        mux.connect_hosts(Vec::new());
        spawn_fresh_roster(&mut mux, &roles, main_cli)?;
        event_loop(terminal, mux, signal, control).await
    })
}

/// The session label used when `--topic` is omitted: the repository's directory
/// name, so `caucus sessions` distinguishes projects instead of listing every
/// session as a generic "caucus session". Falls back to that generic label only
/// when the repo path has no final component (e.g. the filesystem root).
fn default_topic(repo: &std::path::Path) -> String {
    repo.file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| "caucus session".to_string())
}

/// Launch the multiplexer TUI restoring a previously-persisted session
/// (`caucus resume <id>`). Reads `<repo>/.caucus/sessions/<id>/session.json`,
/// recreates every panel in `order_index` order, and restores the layout
/// mode. Fails cleanly with a message when the record is missing or corrupt.
pub fn run_resumed(
    repo: &std::path::Path,
    session_id: crate::session::SessionId,
    roles_file: Option<&std::path::Path>,
    sock: Option<&std::path::Path>,
    prefix: Option<char>,
) -> Result<()> {
    // Resolve the record first — a missing/corrupt `session.json` fails with a
    // pointed message regardless of whether stdout is a tty.
    let record = SessionRecord::read_for_id(repo, session_id).with_context(|| {
        format!(
            "no resumable session '{session_id}' \
             (expected .caucus/sessions/{session_id}/session.json) — \
             run `caucus sessions` to list resumable sessions"
        )
    })?;
    init_logging(repo);
    require_tty()?;
    let config = resumed_config(repo, &record, roles_file)?;
    // Same resolution chain as a fresh launch (`tui::run`).
    let prefix = crate::input::effective_prefix(prefix, config.settings.prefix);
    let session = resumed_session(&record, sock);

    let runtime = tokio::runtime::Runtime::new().context("start tokio runtime")?;
    runtime.block_on(async move {
        let (_guard, terminal, mut mux, signal, control) =
            setup(config, session, prefix, LaunchMode::Resume)?;
        restore_roster(&mut mux, &record)?;
        event_loop(terminal, mux, signal, control).await
    })
}

/// The session a resume runs: the record's, bound at `sock` when given,
/// else at the control socket path the record kept.
fn resumed_session(record: &SessionRecord, sock: Option<&std::path::Path>) -> Session {
    let mut session = Session::from_record(record);
    if let Some(sock) = sock {
        session.control_sock = Some(sock.to_path_buf());
    }
    session
}

/// The configuration a resume runs on: its roles from `roles_file` when the
/// resume names one, else from the roles file the session was started on,
/// else from the `roles.toml` layers.
fn resumed_config(
    repo: &std::path::Path,
    record: &SessionRecord,
    roles_file: Option<&std::path::Path>,
) -> Result<Config> {
    let roles_file = roles_file.or(record.roles_file.as_deref());
    Config::load_with_roles_file(repo, roles_file).context("load caucus configuration")
}

/// Bail cleanly when stdout is not an interactive terminal.
fn require_tty() -> Result<()> {
    if !std::io::IsTerminal::is_terminal(&io::stdout()) {
        bail!(
            "caucus TUI needs an interactive terminal (stdout is not a tty).\n\
             Run `caucus` from a real terminal, or use a subcommand \
             (`caucus doctor`, `caucus role list`, ...)."
        );
    }
    Ok(())
}

/// The resolved type of the ratatui terminal the event loop drives.
type Term = Terminal<CrosstermBackend<Stdout>>;

/// Build the [`Multiplexer`] (with its socket servers), then take the
/// terminal over. Shared by the fresh-launch and resume paths.
fn setup(
    config: Config,
    session: Session,
    prefix: char,
    mode: LaunchMode,
) -> Result<(
    TerminalGuard,
    Term,
    Multiplexer,
    crate::signal::server::SignalServer,
    crate::mcp::control_server::ControlServer,
)> {
    let mouse = config.settings.mouse;
    // Panels tile the *body* — the whole screen minus the one-row status bar.
    let area = body_area(whole_screen()?);
    let (mux, signal_server, control_server) =
        Multiplexer::new(session, config, area, prefix, mode).context("build multiplexer")?;
    let guard = TerminalGuard::enter(mouse)?;
    let mut terminal =
        Terminal::new(CrosstermBackend::new(io::stdout())).context("init ratatui terminal")?;
    terminal.clear().ok();
    Ok((guard, terminal, mux, signal_server, control_server))
}

/// Absolute path of the running `caucus` binary — so the `mcp-serve` child is
/// the exact same build.
fn caucus_bin() -> std::path::PathBuf {
    crate::running_caucus().to_path_buf()
}

/// Spawn a fresh roster: the main worker panel plus one panel per `roles`.
/// `main_cli` selects the main worker's backend (`None` → claude default).
fn spawn_fresh_roster(
    mux: &mut Multiplexer,
    roles: &[String],
    main_cli: Option<AgentCli>,
) -> Result<()> {
    // roles.toml `main`, checked at config load to name a defined role.
    let role = mux.config.roles.main_role().to_string();
    if let Err(err) = mux.spawn_main_panel(&role, &caucus_bin(), main_cli) {
        bail!("failed to spawn the main worker panel: {err:#}");
    }
    for role in roles {
        if let Err(err) = mux.spawn_panel(role, None, None, None) {
            warn!(role = %role, error = %format!("{err:#}"), "skipping initial panel");
        }
    }
    Ok(())
}

/// Recreate every panel of a persisted session in `order_index` order.
///
/// The panel marked `is_main` is the main worker and resumes through
/// `spawn_main_panel_resume` so its agent reloads the caucus MCP server. Legacy
/// records without an explicit marker fall back to `order_index == 0`. Worktree
/// panels re-attach a worktree on their persisted branch; if the branch is gone
/// the panel spawns fresh (no worktree, no `--resume`). A panel that ran on
/// a sub-host comes back once its host connects. The layout mode is restored
/// last.
fn restore_roster(mux: &mut Multiplexer, record: &SessionRecord) -> Result<()> {
    const NOT_RESTORED: &str = "could not be restored on resume";
    // Checked once, before anything is restored, so a missing hook refuses
    // the whole resume.
    if let Err(why) = mux.check_resume_claude(record) {
        bail!("cannot resume session {}: {why}", record.id);
    }
    let bin = caucus_bin();
    mux.undo_unconfirmed_rebinds(record);
    let mut panels = record.panels.clone();
    panels.sort_by_key(|p| p.order_index);
    let has_explicit_main = panels.iter().any(|p| p.is_main);
    let mut restored_main = false;
    mux.connect_hosts(
        panels
            .iter()
            .filter(|p| p.host.is_some())
            .cloned()
            .collect(),
    );

    for panel in &panels {
        if panel.host.is_some() {
            continue;
        }
        let is_main = should_restore_panel_as_main(panel, has_explicit_main, restored_main);
        if is_main {
            restored_main = true;
        }

        // A worktree-backed panel: re-attach a worktree on its persisted
        // branch. The directory was removed on a clean shutdown; the branch
        // (with the agent's commits) persisted. A *crash* leaves the prior
        // directory and its git registration in place, so reconcile any stale
        // caucus-owned checkout of the branch before attaching.
        //
        // A worktree-marked panel MUST resume inside a worktree — never in the
        // repo root with full Edit/Bash, which would silently strip the
        // isolation the user is relying on. So if attach fails (branch gone /
        // unrecoverable), create a fresh isolated worktree instead; only if
        // even that fails is the panel skipped, never run un-isolated.
        let worktree_path = match &panel.worktree_branch {
            Some(branch) => {
                let path = panel.resume_worktree_path(&record.repo_path, record.id);
                crate::worktree::manager::reconcile_stale(&record.repo_path, branch);
                match crate::worktree::manager::attach(&record.repo_path, &path, branch) {
                    Ok(handle) => Some((handle.path, handle.branch)),
                    Err(err) => {
                        warn!(
                            role = %panel.role, branch = %branch, error = %format!("{err}"),
                            "worktree branch unrecoverable on resume — creating a fresh isolated worktree"
                        );
                        match mux.create_role_worktree(&panel.role) {
                            Ok(h) => Some((h.path, h.branch)),
                            Err(e2) => {
                                warn!(
                                    role = %panel.role, error = %format!("{e2}"),
                                    "could not create a fresh worktree — skipping this panel to preserve isolation"
                                );
                                if let Some(old) = panel.panel_id {
                                    mux.close_tasks_of(old, NOT_RESTORED);
                                }
                                continue;
                            }
                        }
                    }
                }
            }
            None => None,
        };

        let relaunch = mux.relaunch_plan(
            &panel.role,
            panel.agent_cli,
            panel.model.clone(),
            panel.claude_session_id.clone(),
        );
        let resumed = relaunch.resume.is_some();
        let result = if is_main {
            // Restore the main worker on its persisted backend (codex or claude).
            mux.spawn_main_panel_resume(&panel.role, &bin, relaunch.resume, relaunch.agent_cli)
        } else {
            mux.spawn_panel_resume(
                &panel.role,
                relaunch.agent_cli,
                relaunch.model,
                worktree_path.as_ref().map(|(p, _)| p.clone()),
                worktree_path.as_ref().map(|(_, b)| b.clone()),
                relaunch.resume,
                // A restored panel keeps its preset role's prompt template; the
                // inline-prompt path is live `spawn_role` only.
                None,
                panel.label.clone(),
                None,
            )
        };
        match result {
            // The panel's id is new: its tasks follow it.
            Ok(new) => mux.rebind_tasks(panel.panel_id, new, resumed),
            Err(err) => {
                warn!(
                    role = %panel.role, error = %format!("{err:#}"),
                    "skipping panel on resume"
                );
                if let Some(old) = panel.panel_id {
                    mux.close_tasks_of(old, NOT_RESTORED);
                }
            }
        }
    }

    // Recounting the roster above only counts surviving panels, so the per-role
    // spawn counter under-counts when a panel was killed mid-session. Raise it
    // back to the persisted high-water mark before any further `spawn_role`, so
    // the next `<role>-N` worktree branch index cannot collide with a surviving
    // branch (and the re-persisted record below carries the true high-water).
    mux.seed_role_counts_floor(&record.role_counts);

    // Every local panel is back or its tasks are closed; a task still naming
    // some other panel (a crash between a rebind and the record's write) has
    // none to come back to.
    let pending: Vec<crate::session::id::PanelId> = panels
        .iter()
        .filter(|p| p.host.is_some())
        .filter_map(|p| p.panel_id)
        .collect();
    mux.close_orphaned_tasks(&pending, NOT_RESTORED);

    // Restore the panel arrangement, then persist the rebuilt roster.
    mux.set_layout_mode(record.layout_mode);
    mux.persist_record();
    // Surface any rounds the prior instance left in flight — preserve their
    // captured work and queue a notice for the resumed main worker so it does
    // not wait forever for a delivery that cannot cross the restart.
    mux.ingest_resumed_rounds();
    Ok(())
}

/// Whether `panel` should be restored as the main worker. New records carry an
/// explicit `is_main` marker; old records did not, so the first ordered panel
/// remains the compatibility fallback. `restored_main` makes corrupted records
/// with multiple markers restore only the first marked panel as main.
fn should_restore_panel_as_main(
    panel: &PanelRecord,
    has_explicit_main: bool,
    restored_main: bool,
) -> bool {
    !restored_main
        && if has_explicit_main {
            panel.is_main
        } else {
            panel.order_index == 0
        }
}

/// The shared event loop: input → signals → control → pump → redraw, until
/// quit. `mux` is consumed; on exit every panel is killed and the terminal is
/// restored by the [`TerminalGuard`] held by the caller.
async fn event_loop(
    mut terminal: Term,
    mut mux: Multiplexer,
    mut signal_server: crate::signal::server::SignalServer,
    mut control_server: crate::mcp::control_server::ControlServer,
) -> Result<()> {
    let mut last_draw = Instant::now();
    // Dirty-gated redraw bookkeeping: `last_sig` is the render signature of the
    // last painted frame (`None` forces the first paint), and `last_forced_draw`
    // is the safety-net timer that repaints periodically even when the signature
    // is unchanged, so any unmodelled draw input degrades to bounded staleness.
    let mut last_sig: Option<u64> = None;
    let mut last_forced_draw = Instant::now();
    // `SIGHUP` is a *trigger to verify*, not a verdict. A genuine hangup (window
    // closed, parent gone, SSH dropped) revokes the controlling terminal; a
    // spurious one (WezTerm delivering `SIGHUP` across a macOS display wake while
    // the window is still open) leaves it attached. The loop probes the terminal
    // to tell them apart and ends the session only when it is confirmed gone for
    // `HANGUP_CONFIRM_WINDOW` — so a display wake can no longer tear down a live
    // session, while a real hangup still ends through the orderly shutdown path.
    let hangup = Arc::new(AtomicBool::new(false));
    spawn_hangup_listener(hangup.clone());
    let mut hangup_suspect_since: Option<Instant> = None;
    // Stdin events come through a dedicated reader thread so terminal I/O
    // can never wedge this loop (see [`spawn_input_reader`]).
    let input_rx = spawn_input_reader();
    // Orphan watch: the hosting-process-death signal the `SIGHUP` machinery
    // cannot see when caucus is its pty's session leader (see [`orphaned`]).
    let initial_ppid = parent_pid();
    let mut orphaned_since: Option<Instant> = None;
    let mut prof = loop_prof::LoopProf::from_env();
    loop {
        // Hosting process gone (tmux server killed, terminal emulator died):
        // confirm over the same window as a hangup, then end the session
        // through the orderly shutdown path so panels are not left running
        // headless.
        if orphaned(initial_ppid, parent_pid()) {
            let since = orphaned_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= HANGUP_CONFIRM_WINDOW {
                warn!(
                    initial_ppid,
                    ?HANGUP_CONFIRM_WINDOW,
                    "hosting process gone (reparented to init); shutting down"
                );
                break;
            }
        } else {
            orphaned_since = None;
        }

        // Begin — or restart — confirming a hangup whenever a `SIGHUP` arrives.
        if hangup.swap(false, Ordering::SeqCst) {
            hangup_suspect_since.get_or_insert_with(Instant::now);
        }
        if let Some(since) = hangup_suspect_since {
            match hangup_verdict(
                controlling_terminal_alive(),
                since.elapsed(),
                HANGUP_CONFIRM_WINDOW,
            ) {
                HangupAction::Survive => {
                    warn!(
                        "SIGHUP received but controlling terminal is still live; \
                         ignoring as a spurious hangup (e.g. a display wake)"
                    );
                    hangup_suspect_since = None;
                }
                HangupAction::Confirm => {
                    warn!(
                        ?HANGUP_CONFIRM_WINDOW,
                        "controlling terminal confirmed gone (SIGHUP, /dev/tty \
                         unopenable for the confirm window); shutting down"
                    );
                    break;
                }
                // Within the confirm window and currently unreachable: keep
                // looping and re-probe next tick.
                HangupAction::Wait => {}
            }
        }

        // 1. Input — received through the reader thread's channel, never by
        //    touching the terminal from this loop (see [`spawn_input_reader`]:
        //    crossterm can wedge inside `poll` on a dead stdin, and pacing is
        //    this loop's own job). The timeout is the old poll window, so the
        //    pump/redraw cadence is unchanged. A read error is transient and
        //    recoverable (display wakes / monitor switches make crossterm
        //    briefly fail inside its SIGWINCH handler): warn and keep the
        //    session alive — the reader thread already backed off. Only a
        //    confirmed hangup or orphaning (checked above) ends the loop.
        let received = input_rx.recv_timeout(Duration::from_millis(4));
        prof.begin();
        match received {
            Ok(Ok(Event::Key(key))) if key.kind == event::KeyEventKind::Press => {
                mux.handle_key(key);
            }
            Ok(Ok(Event::Paste(text))) => {
                // A host-side bracketed paste: deliver it to the focused
                // panel as one paste burst instead of letting it stream
                // key-by-key and submit at every newline.
                mux.handle_paste(&text);
            }
            Ok(Ok(Event::Mouse(mouse))) => {
                // Only delivered when mouse capture is on (`[settings]
                // mouse`).
                mux.handle_mouse(mouse);
            }
            Ok(Ok(Event::Resize(w, h))) => {
                let _ = mux.resize(body_area(Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                }));
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                warn!(error = %e, "terminal read error; continuing");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The reader thread only ends when it cannot deliver (this
                // receiver gone) or never started; either way stdin is lost
                // for good — end the session through the orderly shutdown.
                warn!("stdin reader gone; shutting down");
                break;
            }
        }
        prof.lap("input");

        // 1b. Clipboard — a copy-mode yank (`v` then `y` in the pager) queued an
        //     OSC 52 set-clipboard sequence; emit it to the host terminal so the
        //     selection lands on the system clipboard. Best-effort: terminals
        //     without OSC 52 support silently drop it, and a write error here is
        //     non-fatal (the session keeps running).
        if let Some(seq) = mux.take_pending_clipboard()
            && let Err(e) = write_clipboard_osc(&seq)
        {
            warn!(error = %e, "clipboard OSC 52 write failed");
        }
        prof.lap("clipboard");

        // 2. Signal events — drain whatever the socket server has queued: turn
        //    signals settle panels (a main-panel signal's reply slot may carry
        //    a due round back through the waiting Stop hook), mid-turn notes
        //    are recorded without any state transition, lifecycle signals
        //    close local slash commands (`/compact`, `/clear`) that end no
        //    agent turn. A note's or lifecycle signal's reply slot is always
        //    `None`; dropping a turn signal's slot answers allow.
        while let Ok((event, reply)) = signal_server.signals().try_recv() {
            mux.ingest_signal(event, reply, None);
        }
        // Sub-host signals are applied after the pump below, which takes in
        // the output their panels printed before them.
        let remote_signals = mux.take_remote_signals();
        prof.lap("signals");

        // 3. Control jobs — execute the main worker's queued MCP tool calls against
        //    live panels on this same thread (Invariant I-5).
        mux.drain_control(&mut control_server);
        prof.lap("drain_control");

        // 3b. Deferred worktree spawns — a `spawn_role(worktree=true)` runs its
        //     slow `git worktree add` on a worker thread so it never freezes this
        //     loop; finish any whose worktree is now ready (launch the panel and
        //     answer the deferred MCP call). New panels are pumped by step 4.
        mux.poll_pending_spawns();
        prof.lap("poll_pending_spawns");
        mux.poll_host_spawns();
        prof.lap("poll_host_spawns");

        // 3c. Sub-host lane fetches — record the commits of each remote
        //     worktree lane whose branch has just been fetched here.
        mux.poll_lane_fetches();
        prof.lap("poll_lane_fetches");

        // 3d. Sub-host panels of a resumed session — bring each back once its
        //     host connects.
        mux.poll_host_restores();
        prof.lap("poll_host_restores");

        // 4. PTY pump — drain every panel into its grid + capture, reap exits.
        mux.pump_all();
        mux.ingest_remote_signals(remote_signals);
        prof.lap("pump_all");

        // 4b. Deferred submits — a bracketed paste's submitting Enter is held
        //     out of the paste burst (the agent swallows a `\r` while it commits
        //     a `[Pasted text #N]` placeholder) and written here as a discrete
        //     keypress once its delay has elapsed, a tick after the paste landed.
        //     Each waiting lane steps on the tick: the pump above may have seen
        //     its panel enable bracketed paste, go idle or close a chooser.
        mux.poll_pending_submits();
        prof.lap("poll_pending_submits");

        // 4c. Resume notice — if this session resumed with rounds left in flight
        //     by the prior instance, tell the main worker (whose conversation
        //     reloaded believing its round was live) once it is idle, so it
        //     stops waiting. One-shot; shares the one-push-per-tick gate and
        //     runs before round delivery so the dropped-round notice lands first.
        mux.poll_resume_notice();
        prof.lap("poll_resume_notice");

        // 4d. In-band notifications — drain the OSC 9/99/777 texts the pump
        //     just parsed into each grid and record them on the panel's
        //     manifest timeline (`NotificationSeen`). Capture only — no state
        //     transition, no push — so it competes with nothing below.
        mux.poll_notifications();
        prof.lap("poll_notifications");

        // 4e. Lost-turn recovery — a panel wedged `Working` with no Stop hook
        //     coming (a hookless local slash command like `/model`, or a
        //     dropped Stop) is reconciled to `Idle` once its PTY has sat idle
        //     at a static prompt long enough. Runs after the pump (grids are
        //     fresh) and before the pushes below: a reconciled worker can then
        //     settle, and a reconciled main becomes deliverable, this same tick.
        mux.poll_lost_turns();
        prof.lap("poll_lost_turns");

        // 5. Blocked panels — if a panel in a pending round has stopped on an
        //    interactive chooser or a raw `[y/n]` prompt (no Stop hook fires, so
        //    its round never settles), announce it to the main worker so it can
        //    answer and let the round finish. Runs before round delivery:
        //    unblocking a stuck panel takes precedence, and both share the
        //    one-push-per-tick gate.
        mux.poll_round_blocked_panels();
        prof.lap("poll_round_blocked_panels");

        // 6. Round delivery — if a registered round's panels have now settled
        //    (or its stall alarm is due), assemble their results and
        //    inject them into the main worker's panel (the caucus→main push).
        mux.poll_worker_watches();
        prof.lap("poll_worker_watches");

        // 6a. Parked `wait` calls — answer each whose panel stopped working.
        //     After round delivery, so a backlog task fed this tick has
        //     already turned its panel `working` again.
        mux.poll_waits();
        prof.lap("poll_waits");

        // 6b. Question notices — a panel agent posted a `question` note
        //     (`caucus signal note`); announce it to the main worker. After
        //     round delivery: a finished round is the primary deliverable, and
        //     all pushes share the one-push-per-tick gate.
        mux.poll_notices();
        prof.lap("poll_notices");

        // 6c. Task envelopes — type each panel's next owed A2A task
        //     instruction or notice into it (never over a chooser; main only
        //     when deliverable), and record the ones whose send was written.
        mux.poll_task_delivery();
        prof.lap("poll_task_delivery");

        // 7. Stranded-main guard — if the main worker went idle with no round
        //    registered while sub-panels still run, nothing above can ever
        //    re-prompt it (both pushes need a round). Nudge it. Runs last: it
        //    only fires when `watches` is empty, so it never competes
        //    with steps 5–6 for the one-push-per-tick gate.
        mux.poll_stranded_main();
        prof.lap("poll_stranded_main");

        // 7b. Event stream — publish this tick's `list_panels` row changes to
        //     `subscribe_events` clients. Last, so it sees every change the
        //     steps above made. Free while no client is subscribed.
        mux.publish_panel_events();
        prof.lap("publish_panel_events");

        if mux.should_quit() {
            break;
        }

        // 8. Redraw on the tick — dirty-gated to keep an idle session off the
        //    CPU (an unchanged screen otherwise repaints every 16 ms). The TICK
        //    paces the signature check; within a tick a frame is painted only
        //    when `render_signature` changed since the last paint, plus a
        //    periodic forced repaint as a safety net. A draw failure is treated
        //    like a poll/read error — always transient and recoverable — so a
        //    write hiccup during a display wake or monitor switch does not tear
        //    the session down, and the TICK gate paces it with no extra backoff.
        if last_draw.elapsed() >= TICK {
            // Reconcile the layout's basis with the terminal's *actual* size
            // before deciding to paint. The Resize event is the fast path, but
            // it can be lost: during a display wake crossterm's SIGWINCH-side
            // size query fails mid-transition and the poll/read error is
            // absorbed above — leaving the layout tiling a stale area while
            // ratatui's autoresize already shrank the buffer (the draw layer
            // clips such a frame instead of panicking; see `render::draw`).
            // This probe heals the stale area within one tick. A size error
            // here is the same transient class as a poll error — skip and
            // retry next tick.
            if let Ok(size) = terminal.size() {
                let body = body_area(Rect {
                    x: 0,
                    y: 0,
                    width: size.width,
                    height: size.height,
                });
                if body != mux.area() {
                    let _ = mux.resize(body);
                }
            }
            prof.lap("size_probe");
            let sig = mux.render_signature();
            prof.lap("render_signature");
            let forced = last_forced_draw.elapsed() >= FORCED_REDRAW_INTERVAL;
            if forced || Some(sig) != last_sig {
                if let Err(e) = draw(&mut terminal, &mux) {
                    warn!(error = %e, "terminal draw error; continuing");
                }
                prof.lap("draw");
                last_sig = Some(sig);
                // Any paint — dirty or forced — resets the safety-net timer.
                last_forced_draw = Instant::now();
            }
            last_draw = Instant::now();
        }
        prof.flush_if_due();
    }

    mux.shutdown();
    mux.close_hosts().await;
    terminal.show_cursor().ok();
    Ok(())
}

/// Whole-screen [`Rect`] from the terminal's current size.
fn whole_screen() -> Result<Rect> {
    let (width, height) = crossterm::terminal::size().context("read terminal size")?;
    Ok(Rect {
        x: 0,
        y: 0,
        width,
        height,
    })
}

/// The panel-tiling area: the whole screen minus the one-row status bar at
/// the bottom. Saturating, so a zero-height terminal yields a zero-height
/// body rather than underflowing.
fn body_area(screen: Rect) -> Rect {
    Rect {
        height: screen.height.saturating_sub(1),
        ..screen
    }
}

/// Write a copy-mode OSC 52 set-clipboard sequence to the host terminal. The
/// sequence carries no visible glyphs and leaves the cursor put, so emitting it
/// between ratatui frames does not disturb the drawn screen; stdout is locked
/// and flushed so it is delivered as one uninterrupted burst.
fn write_clipboard_osc(seq: &str) -> io::Result<()> {
    use std::io::Write;
    let mut out = io::stdout().lock();
    out.write_all(seq.as_bytes())?;
    out.flush()
}

/// Draw one frame: every panel, plus a one-line status bar at the bottom.
fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, mux: &Multiplexer) -> Result<()> {
    terminal
        .draw(|frame| {
            let full = frame.area();
            // The last row is the status bar; the multiplexer's layout was
            // already reflowed against the body (whole screen minus this
            // row), so panels tile the body and never overdraw the status.
            let status_row = TuiRect {
                y: full.y + full.height.saturating_sub(1),
                height: 1,
                ..full
            };

            render::draw(frame, mux.layout(), mux.panels(), mux.focused());

            // The transcript overlay paints on top of the panels — draw-time
            // only; the panels keep pumping and input keeps routing.
            if mux.show_transcript() {
                render::draw_transcript(frame, mux.panels(), mux.manifests(), mux.focused());
            }

            // The scrollback pager (`Ctrl-A [`) is modal and supersedes the
            // transcript overlay — drawn last so it sits on top. Panels keep
            // pumping underneath; the pager shows a frozen snapshot.
            if let Some(scroll) = mux.scroll_state() {
                render::draw_scroll_pager(frame, scroll);
            }

            let status = status_line(mux);
            let style = if mux.main_untracked() {
                Style::default().fg(Color::White).bg(Color::Red)
            } else {
                Style::default().fg(Color::Black).bg(Color::Cyan)
            };
            frame.render_widget(Paragraph::new(Span::styled(status, style)), status_row);
        })
        .context("draw frame")?;
    Ok(())
}

/// What the status bar leads with while the main worker's claude is
/// untracked ([`Multiplexer::main_untracked`]), for as long as it is.
const UNTRACKED_MAIN: &str = "main의 claude가 2.1.246보다 낮아 caucus가 추적하지 못합니다 — \
                              claude를 업데이트하고 caucus를 다시 시작하세요";

/// One-line status bar: panel count, focus, working-panel count, and the keymap hint.
fn status_line(mux: &Multiplexer) -> String {
    let line = status_hints(mux);
    if !mux.main_untracked() {
        line
    } else if mux.pending_close().is_some() || mux.scroll_state().is_some() {
        // The modal prompt the user is answering keeps the front of the bar.
        format!("{line} · {UNTRACKED_MAIN}")
    } else {
        format!(" {UNTRACKED_MAIN} ·{line}")
    }
}

fn status_hints(mux: &Multiplexer) -> String {
    let focused = mux
        .focused()
        .and_then(|id| mux.panels().iter().find(|p| p.id == id))
        .map(|p| format!("{} ({})", p.role, p.state_label()))
        .unwrap_or_else(|| "none".into());
    // The close-panel confirm is modal and destructive — it supersedes every
    // other status hint until answered.
    if let Some(id) = mux.pending_close() {
        let role = mux
            .panels()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.role.as_str())
            .unwrap_or("panel");
        return format!(" caucus · close panel '{role}'?   y = close · n/Esc = cancel");
    }
    let prefix = if mux.prefix_armed() { "  [PREFIX]" } else { "" };
    let zoom = if mux.zoomed().is_some() {
        "  [ZOOM]"
    } else {
        ""
    };
    let transcript = if mux.show_transcript() {
        "  [TRANSCRIPT]"
    } else {
        ""
    };
    // While the pager is open it is modal and captures input, so show its own
    // key hints rather than the live keymap.
    if mux.scroll_state().is_some() {
        return " caucus · scrollback · ↑↓ k/j line · PgUp/PgDn page · g/G top/bottom · Esc/q exit"
            .to_string();
    }
    let key = mux.prefix().to_ascii_uppercase();
    let working = mux
        .panels()
        .iter()
        .filter(|p| p.state() == PanelState::Working)
        .count();
    format!(
        " caucus · {} panel(s) · focus: {} · working: {} · \
         Ctrl-{key} then n/p/arrows focus, z zoom, x close, t transcript, [ scroll, q quit{}{}{}",
        mux.panels().len(),
        focused,
        working,
        zoom,
        transcript,
        prefix
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::record::PanelRecord;

    /// While main's claude is untracked the status bar leads with the fix;
    /// otherwise it says nothing of it.
    #[tokio::test]
    async fn the_status_bar_tells_the_user_main_is_untracked() {
        use crate::session::runtime::test_support::{mux, untracked_main};
        let tmp = tempfile::TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        assert!(!status_line(&mux).contains(UNTRACKED_MAIN));
        untracked_main(&mut mux);
        assert!(
            status_line(&mux).starts_with(&format!(" {UNTRACKED_MAIN} · caucus")),
            "{}",
            status_line(&mux)
        );
        mux.shutdown();
    }

    /// A resume that would start a claude where caucus's hooks are missing
    /// is refused with the reason before anything is restored: no panel is
    /// started and the session record is left as it was.
    #[tokio::test]
    async fn a_resume_where_a_claude_cannot_start_restores_nothing() {
        use crate::session::runtime::test_support::{mux, without_claude_hooks};
        let tmp = tempfile::TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        without_claude_hooks(&mut mux, &tmp);
        resume_is_refused(&mut mux, &tmp, "caucus init --install-hook");
    }

    /// Only a resume that starts a claude on this machine checks caucus's
    /// hooks here: one whose claudes run on a sub-host leaves that to its
    /// daemon.
    #[tokio::test]
    async fn only_a_resume_that_starts_a_claude_here_checks_its_hooks() {
        use crate::role::spec::AgentCli::{Claude, Codex};
        let tmp = tempfile::TempDir::new().unwrap();
        let mut mux = crate::session::runtime::test_support::mux(&tmp);

        let panel = |role: &str, agent_cli, order_index, host: Option<&str>| PanelRecord {
            role: role.into(),
            agent_cli,
            model: None,
            label: None,
            order_index,
            is_main: order_index == 0,
            worktree_branch: None,
            claude_session_id: None,
            host: host.map(str::to_owned),
            agent_id: None,
            panel_id: Some(crate::session::id::PanelId::new()),
            attribution: Default::default(),
        };
        let mut record = SessionRecord {
            id: crate::session::SessionId::new(),
            topic: "t".into(),
            repo_path: tmp.path().to_path_buf(),
            created_at: chrono::Utc::now(),
            layout_mode: crate::render::LayoutMode::Tiled,
            panels: vec![
                panel("main", Codex, 0, None),
                panel("worker", Claude, 1, Some("box")),
            ],
            role_counts: std::collections::HashMap::new(),
            roles_file: None,
            control_sock: None,
        };
        assert!(!mux.resume_starts_claude(&record));
        record.panels.push(panel("worker", Claude, 2, None));
        assert!(mux.resume_starts_claude(&record));
        mux.shutdown();
    }

    /// A resumed panel comes back with the label it was spawned with, so two
    /// panels of one role are still told apart, and the record the resume
    /// writes keeps both.
    #[tokio::test]
    async fn a_resume_keeps_each_panels_label() {
        use crate::mcp::McpToolSurface;
        use crate::mcp::protocol::{ControlRequest, ControlResponse, Placement, RoleAsk};
        use crate::session::runtime::test_support::mux;
        let tmp = tempfile::TempDir::new().unwrap();
        let mut gone = mux(&tmp);
        for label in ["fft-a", "fft-b"] {
            let spawn = ControlRequest::SpawnRole {
                ask: RoleAsk {
                    label: Some(label.into()),
                    ..RoleAsk::role("reviewer")
                },
                placement: Placement::default(),
            };
            if !matches!(gone.execute_control(spawn), ControlResponse::Spawned { .. }) {
                eprintln!("skipping: no agent CLI on PATH");
                gone.shutdown();
                return;
            }
        }
        let root = gone.session.root_dir.clone();
        gone.shutdown();
        let mut record = SessionRecord::read(&root).unwrap();
        // The session ran no main worker: keep its first panel out of the
        // slot a record without one restores as main.
        for panel in &mut record.panels {
            panel.order_index += 1;
        }

        let mut back = mux(&tmp);
        restore_roster(&mut back, &record).unwrap();
        let labels = |labels: Vec<Option<String>>| {
            let mut labels: Vec<String> = labels.into_iter().map(Option::unwrap).collect();
            labels.sort();
            labels
        };
        let rows = back.list_panels();
        assert!(rows.iter().all(|row| row.role == "reviewer"));
        assert_eq!(
            labels(rows.into_iter().map(|row| row.label).collect()),
            ["fft-a", "fft-b"]
        );
        let rewritten = SessionRecord::read(&back.session.root_dir).unwrap();
        assert_eq!(
            labels(rewritten.panels.into_iter().map(|p| p.label).collect()),
            ["fft-a", "fft-b"]
        );
        back.shutdown();
    }

    fn resume_is_refused(mux: &mut Multiplexer, tmp: &tempfile::TempDir, says: &str) {
        let panel = |role: &str, agent_cli, order_index| PanelRecord {
            role: role.into(),
            agent_cli,
            model: None,
            label: None,
            order_index,
            is_main: order_index == 0,
            worktree_branch: None,
            claude_session_id: None,
            host: None,
            agent_id: None,
            panel_id: Some(crate::session::id::PanelId::new()),
            attribution: Default::default(),
        };
        let record = SessionRecord {
            id: crate::session::SessionId::new(),
            topic: "t".into(),
            repo_path: tmp.path().to_path_buf(),
            created_at: chrono::Utc::now(),
            layout_mode: crate::render::LayoutMode::Tiled,
            panels: vec![
                panel("main", crate::role::spec::AgentCli::Codex, 0),
                panel("worker", crate::role::spec::AgentCli::Claude, 1),
            ],
            role_counts: std::collections::HashMap::new(),
            roles_file: None,
            control_sock: None,
        };
        let err = restore_roster(mux, &record).unwrap_err().to_string();
        assert!(err.contains(says), "{err}");
        assert!(mux.panels().is_empty());
        mux.shutdown();
    }

    /// A resume loads the roles file its session started on, unless it is
    /// given another, which it then runs on.
    #[test]
    fn a_resume_uses_the_sessions_roles_file_unless_given_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = crate::config::tests::write_roles_file(tmp.path());
        let other = tmp.path().join("other.toml");
        std::fs::write(&other, "[roles.solo]\nsystem_prompt_template = \"\"\n").unwrap();
        let mut record = SessionRecord {
            id: crate::session::SessionId::new(),
            topic: "t".into(),
            repo_path: tmp.path().to_path_buf(),
            created_at: chrono::Utc::now(),
            layout_mode: crate::render::LayoutMode::Tiled,
            panels: Vec::new(),
            role_counts: std::collections::HashMap::new(),
            roles_file: Some(file.clone()),
            control_sock: None,
        };
        let config = resumed_config(tmp.path(), &record, None).unwrap();
        assert_eq!(config.roles_file.as_deref(), Some(file.as_path()));
        assert_eq!(config.roles.main_role(), "bl-main");

        let config = resumed_config(tmp.path(), &record, Some(&other)).unwrap();
        assert_eq!(config.roles_file.as_deref(), Some(other.as_path()));
        assert!(config.roles.get("solo").is_ok());

        record.roles_file = None;
        let config = resumed_config(tmp.path(), &record, None).unwrap();
        assert_eq!(config.roles_file, None);
    }

    /// A resume binds the control socket its session was given, unless it
    /// is given another; a session given none keeps the default path.
    #[test]
    fn a_resume_binds_the_sessions_control_socket_unless_given_one() {
        let mut record = SessionRecord {
            id: crate::session::SessionId::new(),
            topic: "t".into(),
            repo_path: "/repo".into(),
            created_at: chrono::Utc::now(),
            layout_mode: crate::render::LayoutMode::Tiled,
            panels: Vec::new(),
            role_counts: std::collections::HashMap::new(),
            roles_file: None,
            control_sock: Some("/gate/ctl.sock".into()),
        };
        use std::path::Path;
        let path = |s: Session| s.control_sock_path();
        assert_eq!(
            path(resumed_session(&record, None)),
            Path::new("/gate/ctl.sock")
        );
        let other = Path::new("/gate/other.sock");
        assert_eq!(path(resumed_session(&record, Some(other))), other);
        record.control_sock = None;
        assert_eq!(
            path(resumed_session(&record, None)),
            crate::session::runtime::control_socket_path(record.id)
        );
    }

    fn panel_record(order_index: usize, is_main: bool) -> PanelRecord {
        PanelRecord {
            role: format!("role-{order_index}"),
            agent_cli: AgentCli::Claude,
            model: None,
            label: None,
            order_index,
            is_main,
            worktree_branch: None,
            claude_session_id: None,
            host: None,
            agent_id: None,
            panel_id: None,
            attribution: Default::default(),
        }
    }

    #[test]
    fn default_topic_is_the_repo_directory_name() {
        assert_eq!(
            default_topic(std::path::Path::new("/Users/me/codes/caucus")),
            "caucus"
        );
        // No final component → the generic fallback rather than an empty label.
        assert_eq!(default_topic(std::path::Path::new("/")), "caucus session");
    }

    #[test]
    fn restore_main_selection_prefers_explicit_marker_over_order() {
        let first = panel_record(0, false);
        let second = panel_record(1, true);
        assert!(!should_restore_panel_as_main(&first, true, false));
        assert!(should_restore_panel_as_main(&second, true, false));
    }

    #[test]
    fn restore_main_selection_falls_back_for_legacy_records() {
        let first = panel_record(0, false);
        let second = panel_record(1, false);
        assert!(should_restore_panel_as_main(&first, false, false));
        assert!(!should_restore_panel_as_main(&second, false, true));
    }

    // Boundary cases for the SIGHUP classifier (one per invariant boundary, not
    // per scenario): a live terminal always survives; a dead terminal only
    // confirms once the window has elapsed.
    #[test]
    fn hangup_verdict_live_terminal_always_survives() {
        let w = Duration::from_millis(1000);
        assert_eq!(
            hangup_verdict(true, Duration::ZERO, w),
            HangupAction::Survive
        );
        assert_eq!(hangup_verdict(true, w, w), HangupAction::Survive);
        assert_eq!(hangup_verdict(true, w * 2, w), HangupAction::Survive);
    }

    #[test]
    fn hangup_verdict_dead_within_window_waits() {
        let w = Duration::from_millis(1000);
        assert_eq!(hangup_verdict(false, Duration::ZERO, w), HangupAction::Wait);
        assert_eq!(
            hangup_verdict(false, w - Duration::from_millis(1), w),
            HangupAction::Wait
        );
    }

    #[test]
    fn hangup_verdict_dead_past_window_confirms() {
        // The boundary is inclusive: elapsed == window confirms.
        let w = Duration::from_millis(1000);
        assert_eq!(hangup_verdict(false, w, w), HangupAction::Confirm);
        assert_eq!(hangup_verdict(false, w * 2, w), HangupAction::Confirm);
    }

    // A real controlling terminal is openable; the test harness inherits one
    // under `cargo test` from a terminal. When it does not (CI with no tty),
    // the probe returns `false` — either way it must not panic, and the result
    // is a plain bool. This guards the probe against regressions in the retry
    // loop / error mapping without asserting a tty is present.
    #[cfg(unix)]
    #[test]
    fn controlling_terminal_probe_is_total() {
        let _alive: bool = controlling_terminal_alive();
    }

    /// Reparenting to init after starting under a live parent is the orphan
    /// signal (tmux server killed, terminal emulator died).
    #[test]
    fn orphaned_detects_reparenting_to_init() {
        assert!(orphaned(4242, 1));
    }

    /// While the original parent (or any non-init parent) is in place, the
    /// session is hosted — never orphaned.
    #[test]
    fn orphaned_is_false_under_a_live_parent() {
        assert!(!orphaned(4242, 4242));
        assert!(!orphaned(4242, 7));
    }

    /// A process legitimately started under init can never read as orphaned;
    /// otherwise it would confirm shutdown at the first loop iteration.
    #[test]
    fn orphaned_is_false_when_started_under_init() {
        assert!(!orphaned(1, 1));
    }
}
