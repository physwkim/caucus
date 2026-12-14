//! Non-TUI subcommand dispatch (`docs/design.md` §10).
//!
//! `caucus` with no subcommand launches the multiplexer TUI. The subcommands
//! here are for bootstrap, hooks and inspection. Live control (`send_keys`,
//! `spawn_role`, ...) is exposed to the main worker over MCP; `caucus ctl`
//! makes the same calls from a shell.
//!
//! Exit codes follow `docs/design.md` §10.1:
//! `0` ok · `2` user error · `3` environment error · `4` bad caucus state ·
//! `1` unexpected failure.

use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::doctor::{self, Severity};
use crate::role::spec::AgentCli;
use crate::session::id::{PanelId, SessionId};
use crate::signal::{NoteKind, TurnKind};

/// Exit code for an environment error (`docs/design.md` §10.1).
const EXIT_ENV_ERROR: u8 = 3;
/// Exit code for a user error — bad arguments (`docs/design.md` §10.1).
const EXIT_USER_ERROR: u8 = 2;

/// `caucus` — a terminal multiplexer for teams of AI coding agents.
#[derive(Debug, Parser)]
#[command(name = "caucus", version, about)]
pub struct Cli {
    /// Initial panel roster (comma-separated role names). Omit for a lone main
    /// worker panel. Only meaningful when launching the TUI.
    #[arg(long, value_delimiter = ',')]
    pub roles: Vec<String>,

    /// Take the roles from this file instead of `~/.caucus/roles.toml` and
    /// `<repo>/.caucus/roles.toml`; relative paths in it name files beside
    /// it. The session keeps the path, so `caucus resume` loads the same file
    /// unless given another. Only meaningful when launching the TUI (fresh or
    /// `resume`).
    #[arg(long, value_name = "FILE")]
    pub roles_file: Option<PathBuf>,

    /// Bind the session's control socket at this path instead of
    /// `$TMPDIR/caucus-<id>-ctl.sock`, so a client can name it before caucus
    /// starts; call it with `caucus ctl --sock <path>`. The session keeps the
    /// path, so `caucus resume` binds it again unless given another. Only
    /// meaningful when launching the TUI (fresh or `resume`).
    #[arg(long, value_name = "PATH")]
    pub sock: Option<PathBuf>,

    /// Backend CLI for the main worker panel: `claude` (default) or `codex`.
    /// Sub-agent backends are chosen per `spawn_role`, not by this flag. Only
    /// meaningful when launching the TUI.
    #[arg(long, value_enum)]
    pub agent_cli: Option<AgentCli>,

    /// caucus's reserved prefix key — `Ctrl-<letter>` selects caucus commands
    /// (panel focus, zoom, layout, ...). Resolution order: this flag /
    /// `CAUCUS_PREFIX`, then the `[settings] prefix` key
    /// (`~/.caucus/settings.toml` < `<repo>/.caucus/settings.toml`), then the
    /// default `a` (`Ctrl-A`) — which auto-dodges to `Ctrl-B` when launched
    /// inside a tmux whose own prefix is `Ctrl-A`
    /// ([`crate::input::effective_prefix`]). Accepts a bare letter or a
    /// `ctrl-`/`c-`/`^` form. Only meaningful when launching the TUI (fresh
    /// or `resume`).
    #[arg(long, env = "CAUCUS_PREFIX")]
    pub prefix: Option<PrefixKey>,

    /// A short human label for this session, shown in `caucus sessions` so the
    /// list distinguishes runs instead of reading "caucus session" for every
    /// one. Omit to default to the repository's directory name. Only meaningful
    /// when launching a fresh TUI (not `resume`, which keeps the saved topic).
    #[arg(long)]
    pub topic: Option<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The caucus prefix key, parsed from `--prefix` / `CAUCUS_PREFIX`. caucus
/// reserves a `Ctrl-<letter>` chord; the wrapped value is that lowercase
/// letter (e.g. `'b'` for `Ctrl-B`). A leading `ctrl-`, `ctrl+`, `c-`, or `^`
/// is accepted and stripped, so `b`, `ctrl-b`, `C-b`, and `^b` all parse the
/// same. Only ASCII letters are accepted — they are the keys that map cleanly
/// to a `Ctrl` control code.
#[derive(Debug, Clone, Copy)]
pub struct PrefixKey(pub char);

impl FromStr for PrefixKey {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lowered = s.trim().to_ascii_lowercase();
        let key = lowered
            .strip_prefix("ctrl-")
            .or_else(|| lowered.strip_prefix("ctrl+"))
            .or_else(|| lowered.strip_prefix("c-"))
            .or_else(|| lowered.strip_prefix('^'))
            .unwrap_or(&lowered);
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_alphabetic() => Ok(PrefixKey(c)),
            _ => Err(format!(
                "prefix must be a single Ctrl+<letter> key, e.g. `b` or `ctrl-b`; got `{s}`"
            )),
        }
    }
}

/// Non-TUI subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create `.caucus/`, optionally install the machine-wide Stop hook.
    Init {
        /// Also merge the Claude `Stop` hook into `~/.claude/settings.json`.
        #[arg(long)]
        install_hook: bool,
    },
    /// Check caucus version, git + repo, agent CLIs, hook, role allowlists.
    Doctor,
    /// Turn-signal client + (future) related signal subcommands.
    #[command(subcommand)]
    Signal(SignalCommand),
    /// Inspect role definitions.
    #[command(subcommand)]
    Role(RoleCommand),
    /// Report on an A2A task caucus handed this panel.
    #[command(subcommand)]
    Task(TaskCommand),
    /// Sub-host side of remote panels. Run by a main caucus over `ssh`, not
    /// by a human.
    #[command(subcommand)]
    Host(HostCommand),
    /// Stdio MCP server for the main worker panel — forwards the twenty-one
    /// caucus tools to the main process over the control socket
    /// (`docs/design.md` §0 #4). Spawned by the main worker's Claude Code
    /// instance, not by a human.
    McpServe {
        /// Path to the main caucus process's control socket.
        #[arg(long)]
        control_sock: PathBuf,
        /// The panel whose agent runs this server: its calls are made as it.
        #[arg(long)]
        caller: Option<PanelId>,
    },
    /// Make one control-socket call against a running session and print the
    /// reply lines — the main worker's MCP tools (`list_panels`,
    /// `read_panel`, `send_keys`, …) from a shell. Exits 2 on an error reply,
    /// 3 when the socket cannot be reached.
    Ctl {
        /// Control socket path; overrides `--session`.
        #[arg(long)]
        sock: Option<PathBuf>,
        /// Session whose control socket to call (`CAUCUS_SESSION_ID`).
        #[arg(long, env = "CAUCUS_SESSION_ID")]
        session: Option<String>,
        /// Request id echoed on every reply line.
        #[arg(long, default_value = "ctl")]
        id: String,
        /// The panel the call is made as (`caller`), for the A2A methods and
        /// `task_update`; absent is the user.
        #[arg(long)]
        caller: Option<String>,
        /// The MCP tool name, or A2A method, to call.
        method: String,
        /// The tool's arguments, as a JSON object.
        params: Option<String>,
    },
    /// List resumable sessions persisted under `.caucus/sessions/`.
    Sessions {
        /// Output format.
        #[arg(long, value_enum, default_value = "text")]
        format: OutputFormat,
    },
    /// Relaunch the TUI restoring a previously-persisted session.
    Resume {
        /// Session id to resume (see `caucus sessions`).
        session_id: String,
    },
    /// Reclaim disk by pruning old, not-running sessions under
    /// `.caucus/sessions/` (resume records, panel logs, agent manifests).
    /// Dry-run unless `--prune`; git branches and worktrees are left untouched.
    Gc {
        /// Prune sessions older than this window: `30m`, `24h`, `7d`, `2w`
        /// (a bare number is days). Default `7d`.
        #[arg(long, default_value = "7d", value_parser = crate::gc::parse_retention)]
        older_than: chrono::Duration,
        /// Actually delete. Without it, gc only prints what it would remove.
        #[arg(long)]
        prune: bool,
    },
}

/// Output format for listing subcommands.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

/// `caucus task ...` — a panel's side of the A2A tasks it is handed
/// (`docs/design.md` §13.7).
#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    /// Report a task's state, with a one-line status and artifacts. Run by
    /// the panel's agent from its own shell: the socket, session and panel
    /// come from the `CAUCUS_*` env caucus injects, so the agent just runs
    /// `caucus task update <id> --state completed --text "…"`. The report
    /// goes out on the signal socket like `caucus signal note`, from a
    /// sub-host too; caucus answers a refused one with a `[task <id> from
    /// caucus]` message in the panel. Exits 2 when the report itself is wrong,
    /// 3 when the socket cannot be reached.
    Update {
        /// The task id, from the `[task <id> from …]` message.
        task: String,
        /// The state to report.
        #[arg(long, value_enum)]
        state: TaskStateArg,
        /// One line on where the task stands — the answer, the question, the
        /// reason.
        #[arg(long)]
        text: Option<String>,
        /// A text artifact; repeat for more.
        #[arg(long = "artifact")]
        artifacts: Vec<String>,
        /// A UTF-8 file sent as a text artifact; repeat for more.
        #[arg(long = "artifact-file")]
        artifact_files: Vec<PathBuf>,
        /// Path to the caucus turn-signal socket (`CAUCUS_SOCK`).
        #[arg(long, env = "CAUCUS_SOCK")]
        sock: PathBuf,
        /// Session id (`CAUCUS_SESSION_ID`).
        #[arg(long, env = "CAUCUS_SESSION_ID")]
        session: String,
        /// The reporting panel (`CAUCUS_PANEL_ID`).
        #[arg(long, env = "CAUCUS_PANEL_ID")]
        panel: String,
    },
}

/// The states an assignee reports (`caucus task update --state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TaskStateArg {
    Working,
    InputRequired,
    AuthRequired,
    Completed,
    Failed,
    Rejected,
}

impl From<TaskStateArg> for crate::a2a::model::TaskState {
    fn from(s: TaskStateArg) -> Self {
        match s {
            TaskStateArg::Working => Self::Working,
            TaskStateArg::InputRequired => Self::InputRequired,
            TaskStateArg::AuthRequired => Self::AuthRequired,
            TaskStateArg::Completed => Self::Completed,
            TaskStateArg::Failed => Self::Failed,
            TaskStateArg::Rejected => Self::Rejected,
        }
    }
}

/// `caucus signal ...` — the turn-signal hook client.
#[derive(Debug, Subcommand)]
pub enum SignalCommand {
    /// Post a turn signal to the caucus socket. Invoked by the Stop hook
    /// script, not by a human.
    Post {
        /// Path to the caucus turn-signal socket.
        #[arg(
            long,
            required_unless_present = "discover",
            conflicts_with = "discover"
        )]
        sock: Option<PathBuf>,
        /// Session id (`CAUCUS_SESSION_ID`).
        #[arg(
            long,
            required_unless_present = "discover",
            conflicts_with = "discover"
        )]
        session: Option<String>,
        /// Panel id (`CAUCUS_PANEL_ID`).
        #[arg(
            long,
            required_unless_present = "discover",
            conflicts_with = "discover"
        )]
        panel: Option<String>,
        /// No `CAUCUS_*` env (the conversation was re-hosted outside the
        /// panel's process tree): broadcast the payload as an unbound signal
        /// to every live caucus signal socket instead; each server decides
        /// from the payload whether it owns the conversation.
        #[arg(long)]
        discover: bool,
        /// Signal kind.
        #[arg(long, value_enum, default_value = "stop")]
        kind: SignalKindArg,
    },
    /// Post a mid-turn note — structured progress, an artifact reference, or a
    /// question — without ending the turn. Invoked by an agent from its own
    /// shell: the socket and ids default to the `CAUCUS_*` env caucus injects
    /// into every panel, so a panel agent just runs
    /// `caucus signal note --kind progress "half done, 3 files left"`.
    Note {
        /// Path to the caucus turn-signal socket.
        #[arg(long, env = "CAUCUS_SOCK")]
        sock: PathBuf,
        /// Session id (`CAUCUS_SESSION_ID`).
        #[arg(long, env = "CAUCUS_SESSION_ID")]
        session: String,
        /// Panel id (`CAUCUS_PANEL_ID`).
        #[arg(long, env = "CAUCUS_PANEL_ID")]
        panel: String,
        /// Note kind. `question` is forwarded to the main worker.
        #[arg(long, value_enum, default_value = "progress")]
        kind: NoteKindArg,
        /// The note body.
        body: String,
    },
    /// Post a turn signal from codex's `notify` program. codex has no `Stop`
    /// hook; it invokes this on `agent-turn-complete`, appending the event JSON
    /// as the final positional argument (not stdin, unlike the claude hook).
    /// Only an `agent-turn-complete` event posts a `Stop` signal; any other
    /// event is a no-op. Registered via `-c notify=[...]` at spawn, not invoked
    /// by hand.
    CodexNotify {
        /// Path to the caucus turn-signal socket.
        #[arg(long)]
        sock: PathBuf,
        /// Session id (`CAUCUS_SESSION_ID`).
        #[arg(long)]
        session: String,
        /// Panel id (`CAUCUS_PANEL_ID`).
        #[arg(long)]
        panel: String,
        /// The notify event JSON codex appends as the final argument. Absent
        /// (or unparseable) is a no-op rather than an error.
        payload: Option<String>,
    },
}

/// CLI spelling of the signal kinds `caucus signal post` accepts: the
/// [`TurnKind`]s the Stop hook posts, plus the lifecycle hooks (`post-compact`,
/// `session-start`, `prompt-submit`) whose payloads carry their own
/// discriminant on stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SignalKindArg {
    Stop,
    ToolBlocked,
    Error,
    PostCompact,
    SessionStart,
    PromptSubmit,
}

impl SignalKindArg {
    /// The turn kind this argument names, or `None` for a lifecycle kind —
    /// which `run_signal` routes to `post::run_lifecycle` instead.
    fn turn_kind(self) -> Option<TurnKind> {
        match self {
            SignalKindArg::Stop => Some(TurnKind::Stop),
            SignalKindArg::ToolBlocked => Some(TurnKind::ToolBlocked),
            SignalKindArg::Error => Some(TurnKind::Error),
            SignalKindArg::PostCompact
            | SignalKindArg::SessionStart
            | SignalKindArg::PromptSubmit => None,
        }
    }

    /// The lifecycle hook this argument names, or `None` for a turn kind.
    fn lifecycle_hook(self) -> Option<crate::signal::post::LifecycleHook> {
        use crate::signal::post::LifecycleHook;
        match self {
            SignalKindArg::PostCompact => Some(LifecycleHook::PostCompact),
            SignalKindArg::SessionStart => Some(LifecycleHook::SessionStart),
            SignalKindArg::PromptSubmit => Some(LifecycleHook::PromptSubmit),
            SignalKindArg::Stop | SignalKindArg::ToolBlocked | SignalKindArg::Error => None,
        }
    }
}

/// CLI spelling of [`NoteKind`].
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum NoteKindArg {
    Progress,
    Artifact,
    Question,
}

impl From<NoteKindArg> for NoteKind {
    fn from(arg: NoteKindArg) -> Self {
        match arg {
            NoteKindArg::Progress => NoteKind::Progress,
            NoteKindArg::Artifact => NoteKind::Artifact,
            NoteKindArg::Question => NoteKind::Question,
        }
    }
}

/// `caucus host ...` — the sub-host daemon and the bridge `ssh` runs.
#[derive(Debug, Subcommand)]
pub enum HostCommand {
    /// Run the daemon that owns this host's remote panels. Exits at once when
    /// one is already running.
    Serve(HostPathArgs),
    /// Join stdin/stdout to the daemon, starting it first if none is running.
    Bridge(HostPathArgs),
    /// Check this host for a main's `caucus doctor`: the running daemon's
    /// checks, or this process's when none runs; the report is one JSON line.
    Doctor,
    /// Print this build's id, which a main compares with its own before
    /// running the copy of itself it keeps on this host.
    #[command(hide = true)]
    BuildId,
}

/// Overrides for where the sub-host daemon keeps state and listens.
#[derive(Debug, clap::Args)]
pub struct HostPathArgs {
    /// State directory (lock, log, session directories). Default
    /// `~/.caucus/host/<hostname>`, the hostname shortened with a hash when
    /// longer than 32 bytes.
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Control socket. Default `daemon.sock` in the state directory.
    #[arg(long)]
    control_sock: Option<PathBuf>,
    /// Turn-signal socket for panels on this host. Default `signal.sock` in
    /// the state directory.
    #[arg(long)]
    signal_sock: Option<PathBuf>,
}

impl HostPathArgs {
    fn resolve(self) -> Result<crate::host::HostPaths> {
        crate::host::HostPaths::resolve(self.state_dir, self.control_sock, self.signal_sock)
            .context("resolve caucus host paths")
    }
}

/// `caucus role ...` — role inspection.
#[derive(Debug, Subcommand)]
pub enum RoleCommand {
    /// List known roles.
    List,
    /// Show one role's full spec.
    Show {
        /// Role name.
        name: String,
    },
}

/// Process entry point. Parses args and dispatches; returns the process exit
/// code per `docs/design.md` §10.1.
pub fn run() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("caucus: {err:#}");
            ExitCode::from(1)
        }
    }
}

/// Dispatch a parsed [`Cli`]. No subcommand launches the TUI.
fn dispatch(cli: Cli) -> Result<ExitCode> {
    // `None` = no --prefix/CAUCUS_PREFIX given; the TUI resolves it against
    // `[settings] prefix` and the tmux-aware default (`input::effective_prefix`).
    let prefix = cli.prefix.map(|p| p.0);
    match cli.command {
        None => run_tui(
            &cli.roles,
            cli.roles_file,
            cli.sock,
            cli.agent_cli,
            prefix,
            cli.topic,
        ),
        Some(Command::Init { install_hook }) => run_init(install_hook),
        Some(Command::Doctor) => run_doctor(),
        Some(Command::Signal(cmd)) => run_signal(cmd),
        Some(Command::Role(cmd)) => run_role(cmd),
        Some(Command::Host(HostCommand::Serve(args))) => {
            crate::host::daemon::serve(args.resolve()?)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Host(HostCommand::Bridge(args))) => {
            crate::host::bridge::run(&args.resolve()?)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Host(HostCommand::Doctor)) => {
            // The leading newline ends a line the login profile printed
            // without one, as the bridge's does.
            let paths = crate::host::HostPaths::resolve(None, None, None)
                .context("resolve caucus host paths")?;
            let report = doctor::host_doctor(&paths).map_err(anyhow::Error::msg)?;
            println!("\n{}", serde_json::to_string(&report)?);
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Host(HostCommand::BuildId)) => {
            println!(
                "{}",
                crate::host::install::running_build_id().map_err(anyhow::Error::msg)?
            );
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Task(TaskCommand::Update {
            task,
            state,
            text,
            artifacts,
            artifact_files,
            sock,
            session,
            panel,
        })) => run_task_update(
            crate::task_cli::Update {
                task,
                state: state.into(),
                text,
                artifacts,
                files: artifact_files,
            },
            sock,
            session,
            panel,
        ),
        Some(Command::McpServe {
            control_sock,
            caller,
        }) => run_mcp_serve(&control_sock, caller),
        Some(Command::Ctl {
            sock,
            session,
            id,
            caller,
            method,
            params,
        }) => run_ctl(sock, session, id, caller, method, params),
        Some(Command::Sessions { format }) => run_sessions(format),
        Some(Command::Resume { session_id }) => {
            run_resume(&session_id, cli.roles_file, cli.sock, prefix)
        }
        Some(Command::Gc { older_than, prune }) => run_gc(older_than, prune),
    }
}

/// `caucus mcp-serve --control-sock <path>` — run the stdio MCP server.
///
/// Blocks serving JSON-RPC over stdio until `stdin` reaches EOF (the parent
/// Claude Code instance closed the pipe). A control-socket I/O failure is a
/// per-call error surfaced as an MCP tool error, not a process exit.
fn run_mcp_serve(control_sock: &std::path::Path, caller: Option<PanelId>) -> Result<ExitCode> {
    crate::mcp::serve::run(control_sock, caller).context("run caucus mcp-serve")?;
    Ok(ExitCode::SUCCESS)
}

/// `caucus task update <id> --state … [--text …] [--artifact …]… [--artifact-file …]…`.
fn run_task_update(
    update: crate::task_cli::Update,
    sock: PathBuf,
    session: String,
    panel: String,
) -> Result<ExitCode> {
    let (Ok(session_id), Ok(panel_id)) = (SessionId::from_str(&session), PanelId::from_str(&panel))
    else {
        eprintln!("caucus task update: invalid --session '{session}' or --panel '{panel}'");
        return Ok(ExitCode::from(EXIT_USER_ERROR));
    };
    match crate::task_cli::run(&sock, session_id, panel_id, &update) {
        Ok(()) => {
            println!(
                "report on task {} sent; caucus answers a refused report with a \
                 [task {} from caucus] message",
                update.task, update.task
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(crate::task_cli::Failure::Invalid(message)) => {
            eprintln!("caucus task update: {message}");
            Ok(ExitCode::from(EXIT_USER_ERROR))
        }
        Err(crate::task_cli::Failure::Unreachable(message)) => {
            eprintln!("caucus task update: {message}");
            Ok(ExitCode::from(EXIT_ENV_ERROR))
        }
    }
}

/// The control socket `--sock` names, or else `--session`'s; `None` (with
/// the reason printed under `command`) when neither is usable.
fn control_sock(sock: Option<PathBuf>, session: Option<String>, command: &str) -> Option<PathBuf> {
    match (sock, session) {
        (Some(sock), _) => Some(sock),
        (None, Some(session)) => match SessionId::from_str(&session) {
            Ok(session) => Some(crate::session::runtime::control_socket_path(session)),
            Err(err) => {
                eprintln!("{command}: invalid --session id '{session}': {err}");
                None
            }
        },
        (None, None) => {
            eprintln!("{command}: pass --sock or --session (or set CAUCUS_SESSION_ID)");
            None
        }
    }
}

/// `caucus ctl [--sock P | --session ID] [--id ID] [--caller PANEL] <method> [params]`.
fn run_ctl(
    sock: Option<PathBuf>,
    session: Option<String>,
    id: String,
    caller: Option<String>,
    method: String,
    params: Option<String>,
) -> Result<ExitCode> {
    let Some(sock) = control_sock(sock, session, "caucus ctl") else {
        return Ok(ExitCode::from(EXIT_USER_ERROR));
    };
    let params = match params.as_deref().map(serde_json::from_str) {
        None => serde_json::Value::Null,
        Some(Ok(params)) => params,
        Some(Err(err)) => {
            eprintln!("caucus ctl: params is not JSON: {err}");
            return Ok(ExitCode::from(EXIT_USER_ERROR));
        }
    };
    let stream = match std::os::unix::net::UnixStream::connect(&sock) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("caucus ctl: connect to {}: {err}", sock.display());
            return Ok(ExitCode::from(EXIT_ENV_ERROR));
        }
    };
    // This build speaks one A2A version; the other methods ignore it.
    let call = crate::mcp::protocol::ControlCall {
        caller,
        service_params: Some(serde_json::Map::from_iter([(
            "A2A-Version".to_string(),
            crate::a2a::model::PROTOCOL_VERSION.into(),
        )])),
        ..crate::mcp::protocol::ControlCall::new(id, method, params)
    };
    let ok = crate::ctl::exchange(stream, &call, &mut std::io::stdout().lock())?;
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_USER_ERROR)
    })
}

/// The git repository caucus operates on — the current working directory.
fn repo_root() -> Result<PathBuf> {
    std::env::current_dir().context("determine current working directory")
}

/// Launch the full-screen multiplexer TUI (`docs/design.md` §0 #2).
///
/// Builds the session, spawns the main worker panel (on `main_cli`, default
/// claude) plus any `--roles`, and runs the ratatui event loop. When stdout is
/// not a tty, [`crate::tui::run`] fails cleanly with a message rather than
/// panicking.
fn run_tui(
    roles: &[String],
    roles_file: Option<PathBuf>,
    sock: Option<PathBuf>,
    main_cli: Option<AgentCli>,
    prefix: Option<char>,
    topic: Option<String>,
) -> Result<ExitCode> {
    let repo = repo_root()?;
    let sock = absolute_sock(sock)?;
    let (roles_file, sock) = (roles_file.as_deref(), sock.as_deref());
    crate::tui::run(&repo, roles, roles_file, sock, main_cli, prefix, topic)?;
    Ok(ExitCode::SUCCESS)
}

/// `--sock` as an absolute path: the session record keeps it for resume.
fn absolute_sock(sock: Option<PathBuf>) -> Result<Option<PathBuf>> {
    sock.map(|p| std::path::absolute(&p).with_context(|| format!("--sock {}", p.display())))
        .transpose()
}

/// `caucus init [--install-hook]` — create `.caucus/`, optionally write the
/// machine-wide turn-signal script and merge the Claude Stop hook.
fn run_init(install_hook: bool) -> Result<ExitCode> {
    let repo = repo_root()?;
    let outcome = crate::init::run(&repo, install_hook)?;
    eprintln!("caucus init:");
    eprintln!("  .caucus dir:   {}", outcome.caucus_dir.display());
    if let Some(script) = &outcome.hook_script {
        eprintln!("  hook script:   {}", script.display());
    }
    match &outcome.gitignore {
        crate::init::GitignoreOutcome::Updated {
            path,
            created: true,
        } => {
            eprintln!(
                "  .gitignore:    created {} ignoring .caucus/sessions/",
                path.display()
            );
        }
        crate::init::GitignoreOutcome::Updated {
            path,
            created: false,
        } => {
            eprintln!(
                "  .gitignore:    added .caucus/sessions/ to {}",
                path.display()
            );
        }
        crate::init::GitignoreOutcome::AlreadyIgnored { path } => {
            eprintln!(
                "  .gitignore:    session state already ignored in {} — no change",
                path.display()
            );
        }
    }
    match &outcome.hook_install {
        Some(crate::init::HookInstall::Merged {
            settings,
            backup,
            migrated,
        }) => {
            eprintln!("  Claude Stop hook merged: {}", settings.display());
            if *migrated {
                eprintln!("  migrated: removed a stale caucus Stop hook (e.g. sentinel-stop)");
            }
            if let Some(bak) = backup {
                eprintln!("  prior settings backed up: {}", bak.display());
            }
        }
        Some(crate::init::HookInstall::AlreadyPresent { settings }) => {
            eprintln!(
                "  Claude Stop hook already present in {} — no change",
                settings.display()
            );
        }
        None => {
            eprintln!("  (Stop hook not installed — re-run with --install-hook)");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `caucus doctor` — environment + configuration health check.
///
/// Exit code maps from the worst check severity (`docs/design.md` §10.1):
/// any `Error` → `3` (environment error); otherwise `0`.
fn run_doctor() -> Result<ExitCode> {
    let repo = repo_root()?;
    let config = Config::load(&repo).context("load caucus configuration")?;
    let report = doctor::run(&repo, &config);

    eprintln!("caucus doctor — {} check(s):", report.checks.len());
    for check in &report.checks {
        let marker = match check.severity {
            Severity::Ok => "ok  ",
            Severity::Warn => "warn",
            Severity::Error => "ERR ",
        };
        eprintln!("  [{}] {}: {}", marker, check.name, check.detail);
    }

    let code = match report.worst() {
        Severity::Error => EXIT_ENV_ERROR,
        Severity::Ok | Severity::Warn => 0,
    };
    Ok(ExitCode::from(code))
}

/// `caucus signal post ...` — the turn-signal hook client.
fn run_signal(cmd: SignalCommand) -> Result<ExitCode> {
    match cmd {
        SignalCommand::Post {
            sock,
            session,
            panel,
            discover,
            kind,
        } => {
            // When the hook fired, before anything is read: a hook ends a
            // local command only if it fired after that command's Enter.
            let fired_ns = crate::signal::mono_ns();
            if discover {
                // No env, no identity: broadcast the payload as an unbound
                // signal; each live caucus server resolves ownership itself
                // (`docs/design.md` §7.8).
                //
                // Only a *turn* kind can ride the unbound path: `UnboundSignal`
                // carries a `TurnKind`, and panel resolution reads the
                // conversation's transcript lineage — which a lifecycle hook's
                // payload names just as well, but which no lifecycle consumer
                // is wired to yet (design §7.9, known bound). A lifecycle kind
                // here posts nothing rather than failing: a hook process must
                // never fail the panel it runs in.
                let Some(kind) = kind.turn_kind() else {
                    return Ok(ExitCode::SUCCESS);
                };
                crate::signal::post::run_discover(kind, fired_ns)?;
                return Ok(ExitCode::SUCCESS);
            }
            // clap enforces the three flags whenever --discover is absent.
            let (sock, session, panel) = (
                sock.expect("clap requires --sock without --discover"),
                session.expect("clap requires --session without --discover"),
                panel.expect("clap requires --panel without --discover"),
            );
            let session_id = SessionId::from_str(&session)
                .with_context(|| format!("invalid --session id '{session}'"))?;
            let panel_id = PanelId::from_str(&panel)
                .with_context(|| format!("invalid --panel id '{panel}'"))?;
            if let Some(hook) = kind.lifecycle_hook() {
                // A lifecycle hook (`PostCompact` / `SessionStart`) posts a
                // fire-and-forget lifecycle signal; its payload's own
                // `trigger` / `source` field is read from stdin.
                crate::signal::post::run_lifecycle(&sock, session_id, panel_id, hook, fired_ns)?;
                return Ok(ExitCode::SUCCESS);
            }
            let kind = kind.turn_kind().expect("non-lifecycle kind is a turn kind");
            // Reply capability is negotiated by env, never by flag
            // (`docs/design.md` §7.6): the hook script body stays fixed, and a
            // caucus that can answer injects `CAUCUS_HOOK_REPLY=1` into the
            // claude main panel alone — any other combination of binary ages
            // degrades to today's fire-and-forget post.
            let wants_reply = std::env::var("CAUCUS_HOOK_REPLY").as_deref() == Ok("1");
            crate::signal::post::run(&sock, session_id, panel_id, kind, wants_reply, fired_ns)?;
            Ok(ExitCode::SUCCESS)
        }
        SignalCommand::Note {
            sock,
            session,
            panel,
            kind,
            body,
        } => {
            let session_id = SessionId::from_str(&session)
                .with_context(|| format!("invalid --session id '{session}'"))?;
            let panel_id = PanelId::from_str(&panel)
                .with_context(|| format!("invalid --panel id '{panel}'"))?;
            crate::signal::post::run_note(&sock, session_id, panel_id, kind.into(), body)?;
            Ok(ExitCode::SUCCESS)
        }
        SignalCommand::CodexNotify {
            sock,
            session,
            panel,
            payload,
        } => {
            let session_id = SessionId::from_str(&session)
                .with_context(|| format!("invalid --session id '{session}'"))?;
            let panel_id = PanelId::from_str(&panel)
                .with_context(|| format!("invalid --panel id '{panel}'"))?;
            crate::signal::post::run_codex_notify(
                &sock,
                session_id,
                panel_id,
                payload.as_deref(),
                crate::agent::codex_home::dir().as_deref(),
            )?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `caucus role list | show <name>` — role inspection.
fn run_role(cmd: RoleCommand) -> Result<ExitCode> {
    let repo = repo_root()?;
    let config = Config::load(&repo).context("load caucus configuration")?;
    match cmd {
        RoleCommand::List => {
            for spec in config.roles.specs() {
                println!("{:<18} {}", spec.name, spec.description);
            }
            Ok(ExitCode::SUCCESS)
        }
        RoleCommand::Show { name } => match config.roles.get(&name) {
            Ok(spec) => {
                println!("name:            {}", spec.name);
                println!("description:     {}", spec.description);
                println!("agent_cli:       {}", spec.agent_cli.binary());
                println!(
                    "model:           {}",
                    spec.model.as_deref().unwrap_or("(CLI default)")
                );
                println!("permission_mode: {}", spec.permission_mode);
                println!("allowed_tools:   {}", spec.allowed_tools_csv());
                match &spec.tools {
                    Some(tools) => println!("tools:           {}", tools.join(",")),
                    None => println!("tools:           (CLI default)"),
                }
                if let Some(path) = &spec.mcp_config {
                    println!("mcp_config:      {}", path.display());
                }
                println!("strict_mcp:      {}", spec.strict_mcp_config);
                println!("prompt_template: {}", spec.system_prompt_template);
                Ok(ExitCode::SUCCESS)
            }
            Err(err) => {
                eprintln!("caucus: {err}");
                Ok(ExitCode::from(EXIT_USER_ERROR))
            }
        },
    }
}

/// `caucus sessions [--format json]` — list resumable sessions.
///
/// Scans `<repo>/.caucus/sessions/*/session.json`, newest first. Text mode
/// prints id, topic, panel count, and age; JSON mode emits the records array.
fn run_sessions(format: OutputFormat) -> Result<ExitCode> {
    let repo = repo_root()?;
    let records = crate::session::record::discover(&repo);
    match format {
        OutputFormat::Json => {
            let json =
                serde_json::to_string_pretty(&records).context("serialise session records")?;
            println!("{json}");
        }
        OutputFormat::Text => {
            if records.is_empty() {
                eprintln!("caucus: no resumable sessions under .caucus/sessions/");
            } else {
                println!("{:<28} {:<10} {:<8} TOPIC", "SESSION", "AGE", "PANELS");
                let now = chrono::Utc::now();
                for rec in &records {
                    println!(
                        "{:<28} {:<10} {:<8} {}",
                        rec.id,
                        humanize_age(now - rec.created_at),
                        rec.panels.len(),
                        rec.topic,
                    );
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Compact human-readable age string for a `chrono` duration.
fn humanize_age(d: chrono::Duration) -> String {
    let secs = d.num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// `caucus resume <session_id>` — relaunch the TUI restoring a session.
fn run_resume(
    session_id: &str,
    roles_file: Option<PathBuf>,
    sock: Option<PathBuf>,
    prefix: Option<char>,
) -> Result<ExitCode> {
    let repo = repo_root()?;
    let id = SessionId::from_str(session_id)
        .with_context(|| format!("invalid session id '{session_id}'"))?;
    let sock = absolute_sock(sock)?;
    crate::tui::run_resumed(&repo, id, roles_file.as_deref(), sock.as_deref(), prefix)?;
    Ok(ExitCode::SUCCESS)
}

/// `caucus gc [--older-than DUR] [--prune]` — prune old, not-running session
/// state under `.caucus/sessions/`.
///
/// Prints the plan and, only with `--prune`, removes the directories. A removal
/// failure exits `1` (unexpected failure, `docs/design.md` §10.1); a clean run,
/// a dry-run, and "nothing to prune" all exit `0`.
fn run_gc(older_than: chrono::Duration, prune: bool) -> Result<ExitCode> {
    let repo = repo_root()?;
    let plan = crate::gc::plan(&repo, older_than, chrono::Utc::now());

    if plan.prunable.is_empty() && plan.skipped_live.is_empty() {
        eprintln!(
            "caucus gc: no sessions older than {} under .caucus/sessions/",
            humanize_age(older_than)
        );
        return Ok(ExitCode::SUCCESS);
    }

    for id in &plan.skipped_live {
        eprintln!("  skip {id}  (running — lock held)");
    }
    for session in &plan.prunable {
        eprintln!(
            "  {} {:<6} {}",
            session.id,
            humanize_age(session.age),
            session.topic,
        );
    }

    if !prune {
        eprintln!(
            "\n{} session(s) would be pruned. Re-run with --prune to delete.",
            plan.prunable.len()
        );
        return Ok(ExitCode::SUCCESS);
    }

    let report = crate::gc::execute(&plan);
    eprintln!("\ncaucus gc: pruned {} session(s)", report.removed.len());
    for id in &report.raced {
        eprintln!("  kept {id}  (a caucus opened it before deletion)");
    }
    for (id, err) in &report.failed {
        eprintln!("  FAILED {id}: {err}");
    }
    if report.failed.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn no_subcommand_parses() {
        let cli = Cli::try_parse_from(["caucus"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn prefix_flag_defaults_to_unset() {
        // `None` = nothing explicit on the CLI/env — the TUI then resolves
        // `[settings] prefix` and the tmux-aware default `Ctrl-A`
        // (`input::effective_prefix`), so unset must survive parsing as-is.
        let cli = Cli::try_parse_from(["caucus"]).unwrap();
        assert!(cli.prefix.is_none());
    }

    #[test]
    fn prefix_flag_accepts_bare_letter_and_normalises_case() {
        assert_eq!(
            Cli::try_parse_from(["caucus", "--prefix", "B"])
                .unwrap()
                .prefix
                .unwrap()
                .0,
            'b'
        );
    }

    #[test]
    fn prefix_flag_accepts_ctrl_forms() {
        for spec in ["ctrl-b", "ctrl+b", "C-b", "^b", " b "] {
            assert_eq!(
                Cli::try_parse_from(["caucus", "--prefix", spec])
                    .unwrap()
                    .prefix
                    .unwrap()
                    .0,
                'b',
                "spec `{spec}` should parse to 'b'"
            );
        }
    }

    #[test]
    fn prefix_flag_rejects_non_letter_and_multi_char() {
        for bad in ["", "1", "esc", "ab", "ctrl-1"] {
            assert!(
                Cli::try_parse_from(["caucus", "--prefix", bad]).is_err(),
                "spec `{bad}` must be rejected"
            );
        }
    }

    #[test]
    fn signal_post_parses() {
        let cli = Cli::try_parse_from([
            "caucus",
            "signal",
            "post",
            "--sock",
            "/tmp/c.sock",
            "--session",
            "S",
            "--panel",
            "P",
            "--kind",
            "stop",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Signal(SignalCommand::Post { .. }))
        ));
    }

    /// `signal post --discover` parses with no identity flags at all, an
    /// identity flag alongside `--discover` conflicts, and omitting both
    /// `--discover` and the identity flags is an error — the clap wiring the
    /// dispatch's `expect`s rely on.
    /// `task update` reads the kebab-case state, repeats artifacts in order,
    /// and takes the panel from the command line (or `CAUCUS_PANEL_ID`).
    #[test]
    fn task_update_parses_state_and_repeated_artifacts() {
        let cli = Cli::try_parse_from([
            "caucus",
            "task",
            "update",
            "t-1",
            "--state",
            "input-required",
            "--text",
            "which branch?",
            "--artifact",
            "a",
            "--artifact",
            "b",
            "--artifact-file",
            "r.md",
            "--panel",
            "p",
            "--sock",
            "/tmp/c.sock",
            "--session",
            "s",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Task(TaskCommand::Update {
                task,
                state,
                text,
                artifacts,
                artifact_files,
                panel,
                ..
            })) => {
                assert_eq!(task, "t-1");
                assert_eq!(state, TaskStateArg::InputRequired);
                assert_eq!(text.as_deref(), Some("which branch?"));
                assert_eq!(artifacts, ["a", "b"]);
                assert_eq!(artifact_files, [PathBuf::from("r.md")]);
                assert_eq!(panel, "p");
            }
            other => panic!("expected task update, got {other:?}"),
        }
        assert!(
            Cli::try_parse_from([
                "caucus", "task", "update", "t", "--state", "canceled", "--panel", "p"
            ])
            .is_err(),
            "an assignee cannot report canceled"
        );
    }

    #[test]
    fn signal_post_discover_parses_and_excludes_identity_flags() {
        let cli = Cli::try_parse_from(["caucus", "signal", "post", "--discover", "--kind", "stop"])
            .unwrap();
        match cli.command {
            Some(Command::Signal(SignalCommand::Post {
                sock,
                session,
                panel,
                discover,
                ..
            })) => {
                assert!(discover);
                assert!(sock.is_none() && session.is_none() && panel.is_none());
            }
            other => panic!("expected signal post, got {other:?}"),
        }

        assert!(
            Cli::try_parse_from([
                "caucus",
                "signal",
                "post",
                "--discover",
                "--sock",
                "/tmp/c.sock",
            ])
            .is_err(),
            "--sock conflicts with --discover"
        );
        assert!(
            Cli::try_parse_from(["caucus", "signal", "post", "--kind", "stop"]).is_err(),
            "without --discover the identity flags are required"
        );
    }

    /// The lifecycle kinds parse (`--kind post-compact` / `session-start` /
    /// `prompt-submit` are
    /// what the shared hook script passes as its argument), and every kind maps
    /// to exactly one of the two dispatch paths: a turn kind or a lifecycle
    /// hook, never both, never neither — the invariant behind `run_signal`'s
    /// `expect` on the non-lifecycle branch.
    #[test]
    fn signal_post_kind_maps_to_exactly_one_dispatch_path() {
        use crate::signal::post::LifecycleHook;
        for (arg, spec) in [
            (SignalKindArg::Stop, "stop"),
            (SignalKindArg::ToolBlocked, "tool-blocked"),
            (SignalKindArg::Error, "error"),
            (SignalKindArg::PostCompact, "post-compact"),
            (SignalKindArg::SessionStart, "session-start"),
            (SignalKindArg::PromptSubmit, "prompt-submit"),
        ] {
            let cli = Cli::try_parse_from([
                "caucus",
                "signal",
                "post",
                "--sock",
                "/s",
                "--session",
                "S",
                "--panel",
                "P",
                "--kind",
                spec,
            ])
            .unwrap();
            let Some(Command::Signal(SignalCommand::Post { kind, .. })) = cli.command else {
                panic!("--kind {spec} must parse as signal post");
            };
            assert_eq!(kind, arg, "--kind {spec}");
            assert!(
                kind.turn_kind().is_some() != kind.lifecycle_hook().is_some(),
                "--kind {spec} must map to exactly one dispatch path"
            );
        }
        assert_eq!(
            SignalKindArg::PostCompact.lifecycle_hook(),
            Some(LifecycleHook::PostCompact)
        );
        assert_eq!(
            SignalKindArg::SessionStart.lifecycle_hook(),
            Some(LifecycleHook::SessionStart)
        );
    }

    /// `signal note` parses with explicit flags, and the kind defaults to
    /// `progress`. (The env-var defaults are clap `env = "CAUCUS_*"` wiring;
    /// exercising them here would mutate process-global env in a parallel test
    /// run, so only the flag form is parsed.)
    #[test]
    fn signal_note_parses_with_default_kind() {
        let cli = Cli::try_parse_from([
            "caucus",
            "signal",
            "note",
            "--sock",
            "/tmp/c.sock",
            "--session",
            "S",
            "--panel",
            "P",
            "wrote the draft",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Signal(SignalCommand::Note { kind, body, .. })) => {
                assert!(matches!(kind, NoteKindArg::Progress));
                assert_eq!(body, "wrote the draft");
            }
            other => panic!("expected signal note, got {other:?}"),
        }
    }

    #[test]
    fn mcp_serve_parses_control_sock() {
        let panel = PanelId::new();
        let cli = Cli::try_parse_from([
            "caucus",
            "mcp-serve",
            "--control-sock",
            "/tmp/caucus-ctl.sock",
            "--caller",
            &panel.to_string(),
        ])
        .unwrap();
        match cli.command {
            Some(Command::McpServe {
                control_sock,
                caller,
            }) => {
                assert_eq!(control_sock, PathBuf::from("/tmp/caucus-ctl.sock"));
                assert_eq!(caller, Some(panel));
            }
            other => panic!("expected McpServe, got {other:?}"),
        }
    }

    #[test]
    fn ctl_parses_method_and_params() {
        let cli = Cli::try_parse_from([
            "caucus",
            "ctl",
            "--sock",
            "/tmp/c.sock",
            "read_panel",
            r#"{"panel":"x","mode":"screen"}"#,
        ])
        .unwrap();
        match cli.command {
            Some(Command::Ctl {
                sock,
                id,
                method,
                params,
                ..
            }) => {
                assert_eq!(sock, Some(PathBuf::from("/tmp/c.sock")));
                assert_eq!(id, "ctl");
                assert_eq!(method, "read_panel");
                assert_eq!(params.as_deref(), Some(r#"{"panel":"x","mode":"screen"}"#));
            }
            other => panic!("expected Ctl, got {other:?}"),
        }
    }

    #[test]
    fn roles_flag_splits_on_comma() {
        let cli = Cli::try_parse_from(["caucus", "--roles", "architect,backend"]).unwrap();
        assert_eq!(cli.roles, vec!["architect", "backend"]);
    }

    /// `--sock` names the control socket path for a launch and a resume, as
    /// `caucus ctl --sock` names it for a call.
    #[test]
    fn sock_flag_takes_a_path_for_launch_and_resume() {
        let cli = Cli::try_parse_from(["caucus", "--sock", "/run/gate/ctl.sock"]).unwrap();
        assert_eq!(cli.sock, Some(PathBuf::from("/run/gate/ctl.sock")));
        let cli = Cli::try_parse_from(["caucus", "--sock", "ctl.sock", "resume", "01ABC"]).unwrap();
        assert_eq!(cli.sock, Some(PathBuf::from("ctl.sock")));
        assert!(matches!(cli.command, Some(Command::Resume { .. })));
        let sock = absolute_sock(cli.sock).unwrap().unwrap();
        assert_eq!(sock, std::env::current_dir().unwrap().join("ctl.sock"));
    }

    /// `--roles-file` is a path, separate from the `--roles` roster, and is
    /// given before `resume` like `--prefix`.
    #[test]
    fn roles_file_flag_takes_a_path_for_launch_and_resume() {
        let cli = Cli::try_parse_from([
            "caucus",
            "--roles",
            "bl-daq",
            "--roles-file",
            "gate/roles.toml",
        ])
        .unwrap();
        assert_eq!(cli.roles, vec!["bl-daq"]);
        assert_eq!(cli.roles_file, Some(PathBuf::from("gate/roles.toml")));
        let cli = Cli::try_parse_from(["caucus", "--roles-file", "/g/r.toml", "resume", "01ABC"])
            .unwrap();
        assert_eq!(cli.roles_file, Some(PathBuf::from("/g/r.toml")));
        assert!(matches!(cli.command, Some(Command::Resume { .. })));
    }

    #[test]
    fn topic_flag_sets_the_session_label() {
        // Omitted → None (the repo directory name is applied downstream).
        let cli = Cli::try_parse_from(["caucus"]).unwrap();
        assert_eq!(cli.topic, None);
        // `--topic` carries a free-form label, spaces and all.
        let cli = Cli::try_parse_from(["caucus", "--topic", "auth refactor"]).unwrap();
        assert_eq!(cli.topic.as_deref(), Some("auth refactor"));
    }

    #[test]
    fn agent_cli_flag_selects_the_main_worker_backend() {
        // Omitted → None (the claude default is applied downstream).
        let cli = Cli::try_parse_from(["caucus"]).unwrap();
        assert_eq!(cli.agent_cli, None);
        // `--agent-cli codex` selects codex.
        let cli = Cli::try_parse_from(["caucus", "--agent-cli", "codex"]).unwrap();
        assert_eq!(cli.agent_cli, Some(AgentCli::Codex));
        // `--agent-cli claude` is accepted explicitly.
        let cli = Cli::try_parse_from(["caucus", "--agent-cli", "claude"]).unwrap();
        assert_eq!(cli.agent_cli, Some(AgentCli::Claude));
        // An unknown backend is rejected.
        assert!(Cli::try_parse_from(["caucus", "--agent-cli", "gemini"]).is_err());
    }

    #[test]
    fn sessions_subcommand_parses_with_format() {
        let cli = Cli::try_parse_from(["caucus", "sessions", "--format", "json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                format: OutputFormat::Json
            })
        ));
        // Default format is text.
        let cli = Cli::try_parse_from(["caucus", "sessions"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                format: OutputFormat::Text
            })
        ));
    }

    #[test]
    fn resume_subcommand_parses_session_id() {
        let cli = Cli::try_parse_from(["caucus", "resume", "01ABCXYZ"]).unwrap();
        match cli.command {
            Some(Command::Resume { session_id }) => assert_eq!(session_id, "01ABCXYZ"),
            other => panic!("expected Resume, got {other:?}"),
        }
    }

    #[test]
    fn gc_subcommand_parses_with_defaults_and_overrides() {
        // Bare `gc`: 7-day window, dry-run.
        let cli = Cli::try_parse_from(["caucus", "gc"]).unwrap();
        match cli.command {
            Some(Command::Gc { older_than, prune }) => {
                assert_eq!(older_than, chrono::Duration::days(7));
                assert!(!prune);
            }
            other => panic!("expected Gc, got {other:?}"),
        }
        // `--older-than 2w --prune` parses the window and the delete flag.
        let cli = Cli::try_parse_from(["caucus", "gc", "--older-than", "2w", "--prune"]).unwrap();
        match cli.command {
            Some(Command::Gc { older_than, prune }) => {
                assert_eq!(older_than, chrono::Duration::weeks(2));
                assert!(prune);
            }
            other => panic!("expected Gc, got {other:?}"),
        }
        // A bad retention spec is a usage error.
        assert!(Cli::try_parse_from(["caucus", "gc", "--older-than", "7x"]).is_err());
    }

    /// `caucus sessions` discovers a written `session.json`: build a record
    /// under a temp `.caucus/sessions/<id>/`, then confirm `discover` (the
    /// listing's data source) returns it.
    #[test]
    fn sessions_listing_finds_a_written_record() {
        use crate::render::LayoutMode;
        use crate::role::spec::AgentCli;
        use crate::session::record::{PanelRecord, SessionRecord};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path();
        let record = SessionRecord {
            id: SessionId::new(),
            topic: "resume me".into(),
            repo_path: repo.to_path_buf(),
            created_at: chrono::Utc::now(),
            layout_mode: LayoutMode::Tiled,
            panels: vec![PanelRecord {
                role: "main".into(),
                agent_cli: AgentCli::Claude,
                model: None,
                order_index: 0,
                is_main: true,
                worktree_branch: None,
                claude_session_id: Some("conv-1".into()),
                host: None,
                agent_id: None,
                panel_id: None,
            }],
            role_counts: std::collections::HashMap::new(),
            roles_file: None,
            control_sock: None,
        };
        let root = repo
            .join(".caucus")
            .join("sessions")
            .join(record.id.to_string());
        record.write(&root).unwrap();

        let found = crate::session::record::discover(repo);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, record.id);
        assert_eq!(found[0].topic, "resume me");
        assert_eq!(found[0].panels.len(), 1);

        // `humanize_age` produces a compact string for a fresh record.
        let age = humanize_age(chrono::Utc::now() - record.created_at);
        assert!(age.ends_with('s') || age.ends_with('m'), "age: {age}");
    }
}
