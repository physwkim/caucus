//! Agent spawn: turn a [`RoleSpec`] into a new panel running the backend CLI
//! plus a fresh [`AgentManifest`]. See `docs/design.md` §5.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use thiserror::Error;

use crate::pty::PtyCommand;
use crate::role::spec::{AgentCli, ReportsVia, RoleSpec};
use crate::session::id::{PanelId, SessionId};

use super::manifest::AgentManifest;

/// The caucus MCP server registration for the main worker panel: the absolute
/// `caucus` binary and the control socket it serves on. The main worker drives
/// the sub-agent panels through this server's tools (`spawn_role`, `list_panels`,
/// ...). claude registers it with `--mcp-config` and the config inline; codex
/// has no such flag, so its argv injects
/// `-c mcp_servers.caucus.{command,args,tool_timeout_sec}` built from this.
/// Either way the server is told the panel it serves (`--caller`).
/// `None` for every non-main panel — a sub-agent is not an orchestrator and
/// must not receive the caucus tool surface.
#[derive(Debug, Clone)]
pub struct CaucusMcp {
    pub caucus_bin: PathBuf,
    pub control_sock: PathBuf,
}

/// codex turn-completion wiring for one panel.
///
/// codex invokes a `notify` program on `agent-turn-complete`, passing the
/// event JSON as a trailing argument (verified empirically — `-c notify=[...]`
/// is honoured in the interactive TUI mode caucus drives over a PTY). caucus
/// registers `caucus signal codex-notify` as that program, baking this panel's
/// signal socket, session, and panel id into the argv so the short-lived
/// notify process posts the `TurnSignal{Stop}` the claude Stop hook posts. A
/// codex panel is in Screen mode (`docs/design.md` §7.11): that Stop changes
/// no turn, which its screen ends. Set for every codex panel
/// (`build_command`); unused by the claude backend.
#[derive(Debug, Clone)]
pub struct CodexNotify {
    pub caucus_bin: PathBuf,
    pub signal_sock: PathBuf,
    pub session_id: SessionId,
    pub panel_id: PanelId,
}

/// A request to spawn one agent into a new panel.
#[derive(Debug, Clone)]
pub struct SpawnRequest {
    pub session_id: SessionId,
    /// Role to instantiate.
    pub role: RoleSpec,
    /// Main-worker-chosen agent name (e.g. `reviewer-r1`).
    pub agent_name: String,
    /// Main worker override for the backend CLI. `None` uses the role's
    /// `agent_cli` (`docs/design.md` §0 #9).
    pub agent_cli_override: Option<AgentCli>,
    /// Main worker override for the model. `None` uses the role's `model`.
    pub model_override: Option<String>,
    /// Worktree to use as cwd, if this is an execute-phase agent.
    pub worktree_path: Option<PathBuf>,
    /// Session repo root — the directory caucus was launched in
    /// (`std::env::current_dir`). Used as the panel's cwd when it has no
    /// worktree, so a non-worktree panel (the main worker, and any
    /// `worktree=false` sub-agent) runs in the repo the user started caucus in
    /// rather than `$HOME`. Empty `PathBuf` means "unset" (test/default), which
    /// leaves the cwd unspecified.
    pub repo_root: PathBuf,
    /// Session-scoped storage root (`<repo>/.caucus/sessions/<id>/`,
    /// `Session::root_dir`). Injected into the agent as `CAUCUS_SESSION_DIR`:
    /// a shared path every panel can reach — even a `worktree=true` panel,
    /// whose cwd is an isolated worktree — for handoff artifacts (e.g. a
    /// review doc passed between a reviewer and a fixer). Empty `PathBuf` means
    /// "unset" (test/default), which omits the var (mirrors `repo_root`).
    pub session_dir: PathBuf,
    /// Path to the caucus turn-signal socket for this session
    /// (`docs/design.md` §7.1). Injected into the agent as `CAUCUS_SOCK`.
    /// `None` when no socket is wired (e.g. unit tests).
    #[allow(clippy::struct_field_names)]
    pub sock_path: Option<PathBuf>,
    /// When `true`, pass the backend CLI's "skip every permission prompt"
    /// flag, which also makes `allowed_tools` (an auto-approve list) moot: the
    /// role's `tools` / `mcp_config` / `strict_mcp_config` are what restrict
    /// the agent. This only suppresses interactive confirmations that would
    /// otherwise stall an agent inside a non-interactive panel.
    pub skip_permissions: bool,
    /// The Claude Code conversation the agent runs, fixed before launch.
    /// Honoured only by the `claude` backend — codex has no standard resume
    /// flag, so for it the session is ignored and the agent spawns fresh.
    pub claude_session: ClaudeSession,
    /// The role's system-prompt text — either an inline prompt from a free-form
    /// `spawn_role` call or the text resolved from `role.system_prompt_template`
    /// (`crate::role::prompt::resolve`). `None` when the role configures no
    /// prompt. Injected via `claude --append-system-prompt` and via codex
    /// `-c instructions=<text>` (`build_command`). For a sub-agent panel,
    /// `build_command` appends the caucus question contract
    /// ([`crate::role::prompt::SUBAGENT_QUESTION_CONTRACT`]) to this text —
    /// or injects it alone when `None` — followed, when the panel owns a
    /// worktree, by the worktree contract
    /// ([`crate::role::prompt::subagent_worktree_contract`]).
    pub system_prompt: Option<String>,
    /// caucus MCP server registration — set only for the main worker panel (the
    /// orchestrator): `--mcp-config` for claude, `-c mcp_servers.caucus.*` for
    /// codex (`docs/design.md` §0 #4). `None` for sub-agents.
    pub caucus_mcp: Option<CaucusMcp>,
    /// The caucus a panel's hooks (`CAUCUS_BIN`) and a codex panel's `notify`
    /// run. `None` is this running binary (`running_caucus`); a sub-host
    /// panel names the one on its host.
    pub caucus_bin: Option<PathBuf>,
}

/// The caucus binary this process runs, resolved once: on Linux a later
/// `current_exe` names a binary replaced since start (a `cargo install`
/// mid-session) as `<path> (deleted)`, a path that runs nothing.
fn running_caucus() -> &'static std::path::Path {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| std::env::current_exe().unwrap_or_else(|_| PathBuf::from("caucus")))
}

impl Default for SpawnRequest {
    fn default() -> Self {
        Self {
            session_id: SessionId::new(),
            role: RoleSpec {
                name: String::new(),
                description: String::new(),
                allowed_tools: Vec::new(),
                permission_mode: "default".into(),
                system_prompt_template: String::new(),
                agent_cli: AgentCli::Claude,
                model: None,
                tools: None,
                mcp_config: None,
                strict_mcp_config: false,
                skills: Vec::new(),
                reports_via: Default::default(),
            },
            agent_name: String::new(),
            agent_cli_override: None,
            model_override: None,
            worktree_path: None,
            repo_root: PathBuf::new(),
            session_dir: PathBuf::new(),
            sock_path: None,
            skip_permissions: false,
            claude_session: ClaudeSession::new_conversation(),
            system_prompt: None,
            caucus_mcp: None,
            caucus_bin: None,
        }
    }
}

/// The Claude Code conversation a claude panel runs. caucus names it before
/// launch, so an env-less signal of it is matched, and a relaunch resumes it,
/// before its first signal arrives (`docs/design.md` §7.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeSession {
    /// A new conversation under this id (`claude --session-id <uuid>`).
    New(String),
    /// Continue this conversation (`claude --resume <id>`), on the resume
    /// launch path.
    Resume(String),
}

impl ClaudeSession {
    /// A new conversation under a fresh UUID.
    pub fn new_conversation() -> Self {
        Self::New(uuid::Uuid::new_v4().to_string())
    }

    /// The conversation id.
    pub fn id(&self) -> &str {
        match self {
            Self::New(id) | Self::Resume(id) => id,
        }
    }
}

impl SpawnRequest {
    /// Whether this request spawns the **main worker** (orchestrator) panel —
    /// exactly the panel that receives the caucus MCP registration
    /// (`caucus_mcp`, set only by `spawn_main_panel_resume`). Every other
    /// panel is a sub-agent, which gates the sub-agent-only spawn policy:
    /// the question contract and the `AskUserQuestion` disallow
    /// (`build_command`, `claude_args`).
    pub fn is_main(&self) -> bool {
        self.caucus_mcp.is_some()
    }

    /// Effective backend CLI (override beats role default).
    pub fn effective_cli(&self) -> AgentCli {
        self.agent_cli_override.unwrap_or(self.role.agent_cli)
    }

    /// Effective model. An explicit `model_override` always wins. Otherwise the
    /// role's model applies — *unless* a CLI override switched the backend away
    /// from the role's native `agent_cli`: a model id tuned for one backend
    /// (e.g. a claude `opus`) is invalid for another (codex rejects claude ids),
    /// so fall back to the new CLI's own default tier rather than leaking the
    /// native model. This is what lets `--agent-cli codex` (or a codex
    /// `spawn_role` override) reuse a claude-default role without erroring.
    pub fn effective_model(&self) -> Option<String> {
        if let Some(m) = &self.model_override {
            return Some(m.clone());
        }
        match self.agent_cli_override {
            Some(cli) if cli != self.role.agent_cli => None,
            _ => self.role.model.clone(),
        }
    }
}

/// Errors from spawning an agent.
#[derive(Debug, Error)]
pub enum SpawnError {
    #[error("agent spawn: {0}")]
    Spawn(String),
}

/// Outcome of a successful spawn.
#[derive(Debug)]
pub struct SpawnOutcome {
    pub panel_id: PanelId,
    pub manifest: AgentManifest,
    /// The backend CLI command the panel owner launches in the new PTY.
    pub command: PtyCommand,
}

/// Build the [`PtyCommand`] that launches the backend CLI for `request`
/// into the panel identified by `panel_id` (`docs/design.md` §5, §7.1).
///
/// Branches on the effective [`AgentCli`]: `claude` / `codex` have distinct
/// flag surfaces. The `CAUCUS_*` env vars (§7.1) are injected so the
/// agent's turn-signal hook can post back to the caucus socket.
pub(crate) fn build_command(request: &SpawnRequest, panel_id: PanelId) -> PtyCommand {
    let cli = request.effective_cli();
    let model = request.effective_model();

    // Every sub-agent prompt carries the caucus question contract (ask in
    // plain text and end the turn — `role::prompt::SUBAGENT_QUESTION_CONTRACT`):
    // no human sits at a sub-agent's panel, so an interactive chooser stalls it
    // `Working` with no turn signal (§8.3). Appended here, the single spawn
    // path, so it covers preset roles, free-form inline prompts, and roles
    // with no prompt, on both backends. The main worker is exempt — its panel
    // is the one the human actually watches — from every contract but the
    // task contract: main takes tasks too (a gate's root tasks go to it).
    // Every sub-agent prompt also carries the caucus turn contract (when your
    // turn ends, your work is done — `role::prompt::SUBAGENT_TURN_CONTRACT`):
    // caucus's only completion signal is the backend's turn-completion hook, and
    // a round latches a panel's result the instant it settles (Invariant I-9).
    // An agent that backgrounds a long command and ends its turn — or waits on
    // one across turns — therefore reports done while still working, and caucus
    // captures a half-finished result (§4, §8.5).
    // The note contract (`role::prompt::SUBAGENT_NOTE_CONTRACT`) is the
    // mid-turn complement: `caucus signal note` posts progress / artifact /
    // question lines over the signal socket without ending the turn (§7). A
    // role that reports through a tool has no shell, so it is left out.
    // The task contract (`role::prompt::task_contract`) says how to answer a
    // `[task …]` envelope: report through `caucus task update` or the role's
    // tool, not the screen (§13.7).
    // A sub-agent with a worktree also carries the worktree contract: its cwd
    // is the worktree, but the same repo is checked out at the session root
    // too, and nothing else in its context says which checkout is its own — so
    // an invented absolute path lands in the shared tree and races its
    // siblings (`role::prompt::subagent_worktree_contract`, §5).
    let reports = &request.role.reports_via;
    let mut parts: Vec<String> = request.system_prompt.iter().cloned().collect();
    if !request.is_main() {
        parts.push(crate::role::prompt::SUBAGENT_QUESTION_CONTRACT.to_string());
        parts.push(crate::role::prompt::SUBAGENT_TURN_CONTRACT.to_string());
        if *reports == ReportsVia::Shell {
            parts.push(crate::role::prompt::SUBAGENT_NOTE_CONTRACT.to_string());
        }
    }
    // Past `--dangerously-skip-permissions`, which every runtime panel has,
    // neither plan mode nor `allowed_tools` keeps Bash from a shell role
    // (checked with the architect's flags); only a `tools` list without Bash
    // does, and such a role is handed no task (`RoleSpec::can_report_tasks`).
    parts.push(crate::role::prompt::task_contract(reports));
    if !request.is_main()
        && let Some(worktree) = &request.worktree_path
    {
        parts.push(crate::role::prompt::subagent_worktree_contract(worktree));
    }
    let system_prompt = Some(parts.join("\n\n"));

    let caucus_config = request.caucus_mcp.as_ref().map(|mcp| {
        crate::mcp::serve::mcp_config_json(&mcp.caucus_bin, &mcp.control_sock, panel_id).to_string()
    });
    let caucus_bin = request
        .caucus_bin
        .clone()
        .unwrap_or_else(|| running_caucus().to_path_buf());
    let args: Vec<OsString> = match cli {
        AgentCli::Claude => claude_args(
            &request.role,
            model.as_deref(),
            request.skip_permissions,
            caucus_config.as_deref(),
            &request.claude_session,
            system_prompt.as_deref(),
            request.is_main(),
        ),
        // codex has no standard resume flag — `claude_session` is
        // intentionally ignored and the agent spawns fresh. It also has no
        // system-prompt *flag*, but its `-c instructions=<text>` config override
        // sets the agent's base instructions, so the role prompt is injected
        // that way (`codex_args`).
        AgentCli::Codex => {
            // Every codex panel needs turn-completion wiring (codex has no
            // Stop hook): register `caucus signal codex-notify` as codex's
            // `notify` program, baking in this panel's signal socket / session
            // / panel id. Skipped only when no signal socket is wired (unit
            // tests) — then the panel relies on the round fallback as before.
            let notify = request.sock_path.as_ref().map(|sock| CodexNotify {
                caucus_bin: caucus_bin.clone(),
                signal_sock: sock.clone(),
                session_id: request.session_id,
                panel_id,
            });
            codex_args(
                &request.role,
                model.as_deref(),
                request.skip_permissions,
                system_prompt.as_deref(),
                request.caucus_mcp.as_ref().map(|mcp| (mcp, panel_id)),
                notify.as_ref(),
            )
        }
    };

    let mut env: HashMap<String, String> = HashMap::new();
    env.insert(
        "CAUCUS_SESSION_ID".to_string(),
        request.session_id.to_string(),
    );
    env.insert("CAUCUS_PANEL_ID".to_string(), panel_id.to_string());
    if let Some(sock) = &request.sock_path {
        env.insert("CAUCUS_SOCK".to_string(), sock.display().to_string());
        // The hook script posts with the caucus that serves this panel, not
        // a `caucus` found by name, which may be another install that
        // rejects the hook's kind.
        env.insert("CAUCUS_BIN".to_string(), caucus_bin.display().to_string());
        // Hook-reply capability (`docs/design.md` §7.6): only the claude
        // **main** panel's Stop hook is offered a reply — sub panels and the
        // codex backend keep byte-identical wire lines. The env var, not the
        // hook script, is the negotiation: an older caucus never sets it, and
        // a hook running without it never asks.
        if request.is_main() && matches!(cli, AgentCli::Claude) {
            env.insert("CAUCUS_HOOK_REPLY".to_string(), "1".to_string());
        }
    }
    // A guaranteed-shared path for inter-panel handoff artifacts, reachable
    // even from an isolated worktree cwd. Empty means "unset" (test/default).
    if !request.session_dir.as_os_str().is_empty() {
        env.insert(
            "CAUCUS_SESSION_DIR".to_string(),
            request.session_dir.display().to_string(),
        );
    }

    // A panel runs in its worktree if it has one, otherwise the session repo
    // root (the launch dir). Leaving this `None` is not equivalent to "inherit
    // caucus's cwd" — portable-pty resolves an unset cwd to `$HOME`, which is
    // why a non-worktree panel would otherwise start in the home directory.
    let cwd = request.worktree_path.clone().or_else(|| {
        let root = &request.repo_root;
        (!root.as_os_str().is_empty()).then(|| root.clone())
    });

    PtyCommand {
        program: OsString::from(cli.binary()),
        args,
        cwd,
        env,
    }
}

/// `claude` argv: `--model`, `--permission-mode`, `--allowedTools`,
/// `--append-system-prompt <text>` for the role's system prompt, optionally
/// `--dangerously-skip-permissions`, `--mcp-config <path>...` for the main
/// worker panel's caucus server and the role's own config,
/// `--disallowedTools AskUserQuestion` for every sub-agent panel, the role's
/// `--tools` / `--strict-mcp-config` when it sets them, and `--resume <id>` on
/// the resume launch path.
fn claude_args(
    role: &RoleSpec,
    model: Option<&str>,
    skip_permissions: bool,
    caucus_config: Option<&str>,
    session: &ClaudeSession,
    system_prompt: Option<&str>,
    is_main: bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    match session {
        ClaudeSession::Resume(id) => {
            args.push("--resume".into());
            args.push(id.into());
        }
        ClaudeSession::New(id) => {
            args.push("--session-id".into());
            args.push(id.into());
        }
    }
    if let Some(m) = model {
        args.push("--model".into());
        args.push(m.into());
    }
    // Append the role's guidance to claude's default system prompt (the role
    // .md is "claw-code constraints + role-specific", `design.md` §6.1).
    if let Some(prompt) = system_prompt {
        args.push("--append-system-prompt".into());
        args.push(prompt.into());
    }
    args.push("--permission-mode".into());
    args.push(role.permission_mode.as_str().into());
    let tools = role.allowed_tools_csv();
    if !tools.is_empty() {
        args.push("--allowedTools".into());
        args.push(tools.into());
    }
    // `--allowedTools` only skips prompts, which every panel skips already;
    // `--tools` is what takes a built-in tool away. An empty list is `""`.
    if let Some(tools) = &role.tools {
        args.push("--tools".into());
        args.push(tools.join(",").into());
    }
    // No human sits at a sub-agent's panel: an AskUserQuestion chooser would
    // stall it `Working` with no turn signal (§8.3). Disallow the tool; the
    // question contract (`build_command`) has the model ask in plain text and
    // end its turn instead, so the round report carries the question to the
    // main worker. The main worker keeps the tool — the human answers its
    // menus directly.
    if !is_main {
        args.push("--disallowedTools".into());
        args.push("AskUserQuestion".into());
    }
    if skip_permissions {
        args.push("--dangerously-skip-permissions".into());
    }
    if role.strict_mcp_config {
        args.push("--strict-mcp-config".into());
    }
    // `--mcp-config` takes several values; it stays last so nothing after it
    // is read as one.
    let mcp_configs: Vec<OsString> = caucus_config
        .map(OsString::from)
        .into_iter()
        .chain(role.mcp_config.as_deref().map(OsString::from))
        .collect();
    if !mcp_configs.is_empty() {
        args.push("--mcp-config".into());
        args.extend(mcp_configs);
    }
    args
}

/// `codex` argv: `-c features.daemon_auto_start=false` and
/// `-c check_for_update_on_startup=false` (no startup chooser), `--model` (omitted when unset — codex rejects claude model
/// ids), the role's system prompt as `-c instructions=<text>` (codex's base
/// instructions config override — it has no `--append-system-prompt` flag),
/// the caucus MCP server as `-c mcp_servers.caucus.*` for the main worker panel
/// (codex has no `--mcp-config`), the turn-completion `notify` program as
/// `-c notify=[...]` (codex's stand-in for claude's missing Stop hook —
/// [`CodexNotify`]), and either `--dangerously-bypass-approvals-and-sandbox` or
/// a `--sandbox` level coarsely matching the role's permission mode.
///
/// The instructions value is passed raw (no TOML quoting): codex parses a
/// `-c` value as TOML and falls back to the literal string when that fails, so
/// a multi-line markdown role prompt lands verbatim as the agent's base
/// instructions.
fn codex_args(
    role: &RoleSpec,
    model: Option<&str>,
    skip_permissions: bool,
    system_prompt: Option<&str>,
    caucus_mcp: Option<(&CaucusMcp, PanelId)>,
    notify: Option<&CodexNotify>,
) -> Vec<OsString> {
    // Two startup choosers would stop a codex panel before its first turn, and
    // an Enter caucus sends there picks the highlighted option: "Update now"
    // (runs the installer) or "Cancel" (codex exits when the shared background
    // server's feature settings differ). The panel process must also own its
    // agent; the per-launch `-c` overrides below already keep codex off that
    // shared server, and turning off its auto-start drops the warning about it.
    // Not `--no-daemon`: codex before 0.156 rejects the flag, but ignores an
    // unknown feature key. Verified on codex 0.162.
    let mut args: Vec<OsString> = vec![
        "-c".into(),
        "features.daemon_auto_start=false".into(),
        "-c".into(),
        "check_for_update_on_startup=false".into(),
    ];
    if let Some(m) = model {
        args.push("--model".into());
        args.push(m.into());
    }
    if let Some(prompt) = system_prompt {
        args.push("-c".into());
        let mut kv = OsString::from("instructions=");
        kv.push(prompt);
        args.push(kv);
    }
    // The main worker drives sub-agents through the caucus MCP server. codex
    // has no `--mcp-config`; register it via config override, which codex
    // *does* honour (verified: codex starts the server and discovers its tools,
    // unlike the trust gate that ignores `-c`). The command path is quoted as a
    // TOML string; the args are a TOML string array.
    if let Some((mcp, caller)) = caucus_mcp {
        args.push("-c".into());
        let mut command = OsString::from("mcp_servers.caucus.command=\"");
        command.push(mcp.caucus_bin.as_os_str());
        command.push("\"");
        args.push(command);

        args.push("-c".into());
        let mut server_args =
            OsString::from("mcp_servers.caucus.args=[\"mcp-serve\", \"--control-sock\", \"");
        server_args.push(mcp.control_sock.as_os_str());
        server_args.push(format!("\", \"--caller\", \"{caller}\"]"));
        args.push(server_args);

        args.push("-c".into());
        args.push(
            format!(
                "mcp_servers.caucus.tool_timeout_sec={}",
                crate::mcp::serve::TOOL_TIMEOUT_SECS
            )
            .into(),
        );
    }
    // Turn-completion signalling: codex invokes this `notify` program on
    // `agent-turn-complete` with the event JSON appended as a final argument
    // (see [`CodexNotify`]). The program path and args are TOML strings;
    // codex parses the `-c` value as a TOML array.
    if let Some(n) = notify {
        args.push("-c".into());
        let mut v = OsString::from("notify=[\"");
        v.push(n.caucus_bin.as_os_str());
        v.push("\",\"signal\",\"codex-notify\",\"--sock\",\"");
        v.push(n.signal_sock.as_os_str());
        v.push("\",\"--session\",\"");
        v.push(n.session_id.to_string());
        v.push("\",\"--panel\",\"");
        v.push(n.panel_id.to_string());
        v.push("\"]");
        args.push(v);
    }
    if skip_permissions {
        args.push("--dangerously-bypass-approvals-and-sandbox".into());
    } else {
        // Map the role's permission mode onto a codex sandbox level. NOTE: the
        // live spawn path always sets `skip_permissions: true`
        // (`spawn_panel_inner`), so production never reaches this branch — a
        // backgrounded panel cannot answer an approval prompt (see the
        // permission-policy note in README / `design.md` §6). This mapping is
        // the fallback for `skip_permissions == false` (tests today), kept so a
        // future opt-in to gating has a defined sandbox level per mode.
        let sandbox = match role.permission_mode.as_str() {
            "acceptEdits" => "workspace-write",
            "bypassPermissions" => "danger-full-access",
            // `default` / `plan` / anything stricter → read-only.
            _ => "read-only",
        };
        args.push("--sandbox".into());
        args.push(sandbox.into());
    }
    args
}

/// Spawn an agent for `request`: build the manifest, allocate a panel id and
/// the backend CLI command, hand both back to the caller.
///
/// The panel allocation and PTY launch are owned by `panel::lifecycle::spawn`
/// (Invariant I-5); this function produces the [`PtyCommand`] and the fresh
/// [`AgentManifest`] that the panel owner consumes.
pub(crate) fn spawn(request: &SpawnRequest) -> Result<SpawnOutcome, SpawnError> {
    // codex has no flag for any of them; spawning without would hand the
    // agent the tools its role takes away.
    if request.effective_cli() == AgentCli::Codex && request.role.restricts_tools() {
        return Err(SpawnError::Spawn(format!(
            "role `{}` restricts tools (`tools` / `mcp_config` / `strict_mcp_config`), \
             which only the claude backend enforces",
            request.role.name
        )));
    }
    let panel_id = PanelId::new();
    let command = build_command(request, panel_id);
    let cli = request.effective_cli();
    let mut manifest = AgentManifest::new(
        request.session_id,
        panel_id,
        request.role.name.clone(),
        request.agent_name.clone(),
        cli,
        request.effective_model(),
    );
    // The panel's conversation, known before its first signal
    // (`docs/design.md` §7.10).
    if cli == AgentCli::Claude {
        manifest.claude_session_id = Some(request.claude_session.id().to_string());
        manifest.conversation_started = matches!(request.claude_session, ClaudeSession::Resume(_));
    }
    Ok(SpawnOutcome {
        panel_id,
        manifest,
        command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::role::prompt::{
        SUBAGENT_NOTE_CONTRACT, SUBAGENT_QUESTION_CONTRACT, SUBAGENT_TURN_CONTRACT, task_contract,
    };

    fn role() -> RoleSpec {
        RoleSpec {
            name: "reviewer".into(),
            description: "r".into(),
            allowed_tools: vec!["Read".into()],
            permission_mode: "default".into(),
            system_prompt_template: "roles/reviewer.md".into(),
            agent_cli: AgentCli::Claude,
            model: Some("opus".into()),
            tools: None,
            mcp_config: None,
            strict_mcp_config: false,
            skills: Vec::new(),
            reports_via: Default::default(),
        }
    }

    #[test]
    fn override_beats_role_default() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            agent_cli_override: Some(AgentCli::Codex),
            model_override: Some("o3".into()),
            ..SpawnRequest::default()
        };
        assert_eq!(req.effective_cli(), AgentCli::Codex);
        assert_eq!(req.effective_model().as_deref(), Some("o3"));
    }

    #[test]
    fn falls_back_to_role_default() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        assert_eq!(req.effective_cli(), AgentCli::Claude);
        assert_eq!(req.effective_model().as_deref(), Some("opus"));
    }

    /// A CLI override that switches the backend away from the role's native
    /// `agent_cli` drops the role's (native-tuned) model: a claude `opus` id
    /// must not leak onto a codex invocation. This is what makes
    /// `--agent-cli codex` reuse the claude-default `main` role without codex
    /// rejecting the model.
    #[test]
    fn override_to_a_different_backend_drops_the_roles_native_model() {
        let req = SpawnRequest {
            role: role(), // claude + opus
            agent_name: "main-1".into(),
            agent_cli_override: Some(AgentCli::Codex),
            ..SpawnRequest::default()
        };
        assert_eq!(req.effective_cli(), AgentCli::Codex);
        assert_eq!(
            req.effective_model(),
            None,
            "claude model must not leak onto a codex override"
        );
    }

    /// An override matching the role's native backend keeps the role model.
    #[test]
    fn override_to_the_same_backend_keeps_the_role_model() {
        let req = SpawnRequest {
            role: role(), // claude + opus
            agent_name: "x".into(),
            agent_cli_override: Some(AgentCli::Claude),
            ..SpawnRequest::default()
        };
        assert_eq!(req.effective_model().as_deref(), Some("opus"));
    }

    fn args_of(cmd: &PtyCommand) -> Vec<String> {
        cmd.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn claude_argv_has_model_mode_and_tools() {
        let mut r = role();
        r.allowed_tools = vec!["Read".into(), "Grep".into()];
        r.permission_mode = "plan".into();
        let req = SpawnRequest {
            role: r,
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert_eq!(cmd.program, OsString::from("claude"));
        let args = args_of(&cmd);
        assert!(args.windows(2).any(|w| w == ["--model", "opus"]));
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "plan"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--allowedTools", "Read,Grep"])
        );
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
    }

    /// The contracts every sub-agent carries, in the order `build_command`
    /// appends them: ask in plain text and end the turn
    /// ([`SUBAGENT_QUESTION_CONTRACT`]), do not end that turn with work
    /// still running ([`SUBAGENT_TURN_CONTRACT`]), how to post mid-turn
    /// notes ([`SUBAGENT_NOTE_CONTRACT`]) and how to report a task
    /// ([`task_contract`]), for a role that reports from its shell.
    fn subagent_contracts() -> String {
        format!(
            "{SUBAGENT_QUESTION_CONTRACT}\n\n{SUBAGENT_TURN_CONTRACT}\n\n{SUBAGENT_NOTE_CONTRACT}\n\n{}",
            task_contract(&ReportsVia::Shell)
        )
    }

    /// A sub-agent's resolved role prompt is injected with the caucus contracts
    /// appended — ask in plain text rather than through an interactive chooser,
    /// and never end a turn with work still in flight (`build_command`).
    #[test]
    fn claude_argv_injects_resolved_system_prompt_with_question_contract() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            system_prompt: Some("You are a reviewer.".into()),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let expected = format!("You are a reviewer.\n\n{}", subagent_contracts());
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == expected),
            "args: {args:?}"
        );
    }

    /// A sub-agent whose role configures no prompt still gets both contracts —
    /// they matter most exactly when the role gives no guidance of its own.
    #[test]
    fn claude_subagent_without_role_prompt_still_gets_the_contract() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == subagent_contracts()),
            "args: {args:?}"
        );
    }

    /// The turn contract is what caucus's completion signal rests on: the panel
    /// settles the moment its turn ends, and a round latches its result there
    /// (Invariant I-9). A sub-agent that backgrounds a long command and ends the
    /// turn — the failure that made a round deliver a half-finished result and
    /// then be corrupted by the wake-up turn — must be told so at spawn.
    #[test]
    fn every_subagent_carries_the_turn_contract() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            system_prompt: Some("You are a reviewer.".into()),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let prompt = args
            .windows(2)
            .find(|w| w[0] == "--append-system-prompt")
            .map(|w| w[1].clone())
            .expect("system prompt injected");
        assert!(prompt.contains(SUBAGENT_TURN_CONTRACT), "prompt: {prompt}");
    }

    /// A role that reports through a tool is told to use that tool for tasks,
    /// and is not told about `caucus signal note`, which needs the shell it
    /// does not have.
    #[test]
    fn a_tool_role_gets_contracts_for_its_tool() {
        let mut role = role();
        role.reports_via = ReportsVia::Tool("task_update".into());
        let req = SpawnRequest {
            role,
            agent_name: "bl-daq-1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let prompt = args
            .windows(2)
            .find(|w| w[0] == "--append-system-prompt")
            .map(|w| w[1].clone())
            .expect("system prompt injected");
        assert!(
            prompt.contains("call the `task_update` tool"),
            "prompt: {prompt}"
        );
        assert!(prompt.contains(SUBAGENT_TURN_CONTRACT), "prompt: {prompt}");
        assert!(!prompt.contains("caucus task update"), "prompt: {prompt}");
        assert!(!prompt.contains("caucus signal"), "prompt: {prompt}");
    }

    /// The main worker is exempt from the sub-agent contracts: it is the panel
    /// a human watches, and it is the one that *registers* rounds rather than
    /// settling into them. It takes tasks too (a gate's root tasks), so it
    /// carries the task contract, and nothing else.
    #[test]
    fn the_main_worker_gets_only_the_task_contract() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "main-1".into(),
            system_prompt: Some("You are the main worker.".into()),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let prompt = args
            .windows(2)
            .find(|w| w[0] == "--append-system-prompt")
            .map(|w| w[1].clone())
            .expect("system prompt injected");
        assert_eq!(
            prompt,
            format!(
                "You are the main worker.\n\n{}",
                task_contract(&ReportsVia::Shell)
            )
        );
    }

    /// A main worker whose role reports through a tool, like the beamline's
    /// bl-main, is told to report with that tool.
    #[test]
    fn a_tool_role_main_gets_the_task_contract_for_its_tool() {
        let mut role = role();
        role.reports_via = ReportsVia::Tool("task_update".into());
        let req = SpawnRequest {
            role,
            agent_name: "bl-main".into(),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(
            args.windows(2).any(|w| w
                == [
                    "--append-system-prompt".to_string(),
                    task_contract(&ReportsVia::Tool("task_update".into()))
                ]),
            "args: {args:?}"
        );
    }

    /// A sub-agent that owns a worktree is told which checkout is its own, by
    /// absolute path. Without this it can only infer one, and the inference
    /// lands in the shared session checkout that every sibling panel shares.
    #[test]
    fn claude_worktree_subagent_prompt_names_its_worktree() {
        let wt = PathBuf::from("/repo/.caucus/worktrees/edge-1");
        let req = SpawnRequest {
            role: role(),
            agent_name: "edge-1".into(),
            system_prompt: Some("You are a porter.".into()),
            worktree_path: Some(wt.clone()),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let prompt = args
            .windows(2)
            .find(|w| w[0] == "--append-system-prompt")
            .map(|w| w[1].clone())
            .expect("system prompt injected");
        assert!(prompt.starts_with("You are a porter."), "prompt: {prompt}");
        assert!(
            prompt.contains(SUBAGENT_QUESTION_CONTRACT),
            "prompt: {prompt}"
        );
        assert!(
            prompt.contains("/repo/.caucus/worktrees/edge-1"),
            "prompt: {prompt}"
        );
    }

    /// A sub-agent sharing the main checkout has no worktree to be confined to,
    /// so it must NOT be handed the worktree contract — there is no second
    /// checkout for it to confuse with its own. It still carries the two
    /// unconditional contracts.
    #[test]
    fn claude_subagent_without_worktree_gets_no_worktree_contract() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == subagent_contracts()),
            "args: {args:?}"
        );
    }

    /// The worktree contract is backend-neutral: codex takes its instructions
    /// through `-c instructions=<text>`, and must carry the same confinement.
    #[test]
    fn codex_worktree_subagent_prompt_names_its_worktree() {
        let wt = PathBuf::from("/repo/.caucus/worktrees/edge-1");
        let req = SpawnRequest {
            role: role(),
            agent_cli_override: Some(AgentCli::Codex),
            agent_name: "edge-1".into(),
            system_prompt: Some("You are a porter.".into()),
            worktree_path: Some(wt),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(
            args.iter()
                .any(|a| a.contains("/repo/.caucus/worktrees/edge-1")),
            "args: {args:?}"
        );
    }

    /// The main worker's prompt leads untouched, with no question contract:
    /// its panel is the one the human actually watches, so it may ask
    /// directly.
    #[test]
    fn claude_main_prompt_is_not_rewritten() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "main-1".into(),
            system_prompt: Some("You are the main worker.".into()),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let prompt = args
            .windows(2)
            .find(|w| w[0] == "--append-system-prompt")
            .map(|w| w[1].clone())
            .expect("system prompt injected");
        assert!(
            prompt.starts_with("You are the main worker.\n\n"),
            "{prompt}"
        );
        assert!(!prompt.contains(SUBAGENT_QUESTION_CONTRACT), "{prompt}");
    }

    /// A main worker with no role prompt appends the task contract alone.
    #[test]
    fn claude_main_argv_appends_only_the_task_contract_when_unset() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "main-1".into(),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(
            args.windows(2).any(|w| w
                == [
                    "--append-system-prompt".to_string(),
                    task_contract(&ReportsVia::Shell)
                ]),
            "args: {args:?}"
        );
    }

    /// Every claude sub-agent disallows `AskUserQuestion`: nothing answers an
    /// interactive chooser in a sub-agent panel, so the menu would stall it
    /// `Working` with no turn signal. The question contract has it ask in
    /// plain text instead.
    #[test]
    fn claude_subagent_argv_disallows_ask_user_question() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(
            args.windows(2)
                .any(|w| w == ["--disallowedTools", "AskUserQuestion"]),
            "args: {args:?}"
        );
    }

    /// The main worker keeps `AskUserQuestion` — the human answers its menus
    /// directly in the TUI.
    #[test]
    fn claude_main_argv_keeps_ask_user_question() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "main-1".into(),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(!args.contains(&"--disallowedTools".to_string()));
    }

    /// codex has no `--append-system-prompt` flag, so a resolved role prompt is
    /// injected via the `-c instructions=<text>` config override instead — the
    /// value passed raw (no TOML quoting) as one argv element. A codex
    /// sub-agent's prompt carries the question contract too: the contract is
    /// backend-neutral (codex has no `--disallowedTools`, so the prompt is its
    /// only enforcement).
    #[test]
    fn codex_argv_injects_system_prompt_as_instructions_config() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "sr".into(),
            system_prompt: Some("ROLE GUIDANCE\nsecond line".into()),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        // No claude flag leaks onto a codex invocation.
        assert!(!args.contains(&"--append-system-prompt".to_string()));
        assert!(!args.contains(&"--disallowedTools".to_string()));
        // The prompt rides as `-c instructions=<raw text>`, contracts appended.
        let expected = format!(
            "instructions=ROLE GUIDANCE\nsecond line\n\n{}",
            subagent_contracts()
        );
        assert!(
            args.windows(2).any(|w| w[0] == "-c" && w[1] == expected),
            "codex argv must carry the role prompt via -c instructions=: {args:?}"
        );
    }

    /// With no role prompt, a codex **main worker**'s `-c instructions=`
    /// override is the task contract alone.
    #[test]
    fn codex_main_instructions_are_only_the_task_contract_when_unset() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "main-1".into(),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let expected = format!("instructions={}", task_contract(&ReportsVia::Shell));
        assert!(
            args.windows(2).any(|w| w[0] == "-c" && w[1] == expected),
            "args: {args:?}"
        );
    }

    /// A codex sub-agent with no role prompt still gets the question contract
    /// as its `-c instructions=` override.
    #[test]
    fn codex_subagent_without_role_prompt_still_gets_the_contract() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "sr".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        let expected = format!("instructions={}", subagent_contracts());
        assert!(
            args.windows(2).any(|w| w[0] == "-c" && w[1] == expected),
            "codex argv must carry the contracts via -c instructions=: {args:?}"
        );
    }

    /// A codex main worker panel (codex backend + `caucus_mcp` set) registers
    /// the caucus MCP server via `-c mcp_servers.caucus.{command,args}` — codex
    /// has no `--mcp-config`, so this is how it gains the tool surface to drive
    /// sub-agents.
    #[test]
    fn codex_argv_registers_the_caucus_mcp_server() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "main-1".into(),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
            ..SpawnRequest::default()
        };
        let panel = PanelId::new();
        let args = args_of(&build_command(&req, panel));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c"
                    && w[1] == "mcp_servers.caucus.command=\"/usr/local/bin/caucus\""),
            "codex must register the caucus server command: {args:?}"
        );
        assert!(
            args.windows(2).any(|w| w[0] == "-c"
                && w[1]
                    == format!(
                        "mcp_servers.caucus.args=[\"mcp-serve\", \"--control-sock\", \
                         \"/repo/.caucus/sessions/S1/control.sock\", \"--caller\", \"{panel}\"]"
                    )),
            "codex must register the caucus server args: {args:?}"
        );
        let timeout = format!(
            "mcp_servers.caucus.tool_timeout_sec={}",
            crate::mcp::serve::TOOL_TIMEOUT_SECS
        );
        assert!(
            args.windows(2).any(|w| w[0] == "-c" && w[1] == timeout),
            "codex must raise the caucus tool timeout above the longest wait: {args:?}"
        );
        // No claude-only MCP flag leaks onto a codex invocation.
        assert!(!args.contains(&"--mcp-config".to_string()));
    }

    /// A codex sub-agent (no `caucus_mcp`) carries no MCP registration — only
    /// the main worker is an orchestrator.
    #[test]
    fn codex_argv_omits_mcp_when_not_the_main_panel() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(!args.iter().any(|a| a.starts_with("mcp_servers.caucus")));
    }

    /// Every codex panel gets turn-completion wiring: codex has no Stop hook,
    /// so caucus registers `caucus signal codex-notify` as codex's `notify`
    /// program via `-c notify=[...]`, baking in the panel's signal socket,
    /// session, and panel id.
    #[test]
    fn codex_argv_registers_the_turn_completion_notify() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "reviewer-r1".into(),
            sock_path: Some(PathBuf::from("/repo/.caucus/sessions/S1/caucus.sock")),
            ..SpawnRequest::default()
        };
        let panel = PanelId::new();
        let args = args_of(&build_command(&req, panel));
        let notify = args
            .windows(2)
            .find(|w| w[0] == "-c" && w[1].starts_with("notify=["))
            .map(|w| w[1].clone())
            .expect("codex argv must register a notify program");
        assert!(
            notify.contains("\",\"signal\",\"codex-notify\","),
            "notify must invoke `caucus signal codex-notify`: {notify}"
        );
        assert!(
            notify.contains("\"--sock\",\"/repo/.caucus/sessions/S1/caucus.sock\""),
            "notify must carry the signal socket: {notify}"
        );
        assert!(
            notify.contains(&format!("\"--session\",\"{}\"", req.session_id)),
            "notify must carry the session id: {notify}"
        );
        assert!(
            notify.contains(&format!("\"--panel\",\"{panel}\"")),
            "notify must carry this panel's id: {notify}"
        );
    }

    /// With no signal socket wired (the default/unit-test `SpawnRequest`), codex
    /// carries no `notify` registration — the panel falls back to the round
    /// fallback timer, exactly as before this wiring existed.
    #[test]
    fn codex_argv_omits_notify_without_a_signal_socket() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(!args.iter().any(|a| a.starts_with("notify=[")));
    }

    /// Every codex panel, main or sub-agent, starts past both startup
    /// choosers: with the shared background server's auto-start off, and
    /// without the update check. `--no-daemon` stays out: codex before 0.156
    /// rejects it.
    #[test]
    fn codex_argv_skips_the_startup_choosers() {
        for caucus_mcp in [
            None,
            Some(CaucusMcp {
                caucus_bin: PathBuf::from("/usr/local/bin/caucus"),
                control_sock: PathBuf::from("/repo/.caucus/sessions/S1/control.sock"),
            }),
        ] {
            let mut r = role();
            r.agent_cli = AgentCli::Codex;
            r.model = None;
            let req = SpawnRequest {
                role: r,
                agent_name: "sr".into(),
                caucus_mcp,
                ..SpawnRequest::default()
            };
            let args = args_of(&build_command(&req, PanelId::new()));
            assert!(!args.contains(&"--no-daemon".to_string()), "{args:?}");
            assert!(
                args.windows(2)
                    .any(|w| w == ["-c", "features.daemon_auto_start=false"]),
                "{args:?}"
            );
            assert!(
                args.windows(2)
                    .any(|w| w == ["-c", "check_for_update_on_startup=false"]),
                "{args:?}"
            );
        }
    }

    #[test]
    fn claude_skip_permissions_flag() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            skip_permissions: true,
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert!(args_of(&cmd).contains(&"--dangerously-skip-permissions".to_string()));
    }

    #[test]
    fn codex_argv_uses_sandbox_for_permission_mode() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.permission_mode = "acceptEdits".into();
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "sr".into(),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert_eq!(cmd.program, OsString::from("codex"));
        let args = args_of(&cmd);
        assert!(
            args.windows(2)
                .any(|w| w == ["--sandbox", "workspace-write"])
        );
        // No claude model id leaks into a codex invocation.
        assert!(!args.contains(&"--model".to_string()));
    }

    #[test]
    fn codex_bypass_flag_when_skip_permissions() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "sr".into(),
            skip_permissions: true,
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        let args = args_of(&cmd);
        assert!(args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(!args.contains(&"--sandbox".to_string()));
    }

    /// No role caucus ships sets a tool restriction, so their argv carries
    /// none of its flags: behaviour stays what `--allowedTools` gave before.
    #[test]
    fn shipped_roles_pass_no_tool_restriction_flags() {
        for spec in crate::config::embedded_defaults() {
            let req = SpawnRequest {
                role: spec.clone(),
                agent_name: "x-1".into(),
                ..SpawnRequest::default()
            };
            let args = args_of(&build_command(&req, PanelId::new()));
            for flag in ["--tools", "--strict-mcp-config", "--mcp-config"] {
                assert!(
                    !args.iter().any(|a| a == flag),
                    "role {} passes {flag}: {args:?}",
                    spec.name
                );
            }
        }
    }

    /// A restricting role passes `--tools` (empty list as `""`), then
    /// `--strict-mcp-config`, then its config as the last `--mcp-config`.
    #[test]
    fn claude_argv_carries_the_role_tool_restriction() {
        let mut r = role();
        r.tools = Some(Vec::new());
        r.mcp_config = Some(PathBuf::from("/srv/gate/daq.json"));
        r.strict_mcp_config = true;
        let req = SpawnRequest {
            role: r,
            agent_name: "bl-daq-1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(args.windows(2).any(|w| w == ["--tools", ""]), "{args:?}");
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        assert_eq!(
            args[args.len() - 2..],
            ["--mcp-config".to_string(), "/srv/gate/daq.json".to_string()]
        );

        let mut named = role();
        named.tools = Some(vec!["Read".into(), "Grep".into()]);
        let req = SpawnRequest {
            role: named,
            agent_name: "x-1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(args.windows(2).any(|w| w == ["--tools", "Read,Grep"]));
    }

    /// The main worker keeps its caucus server alongside its role's config,
    /// in one `--mcp-config`, so `--strict-mcp-config` drops neither.
    #[test]
    fn claude_main_argv_passes_both_mcp_configs() {
        let mut r = role();
        r.mcp_config = Some(PathBuf::from("/srv/gate/main.json"));
        r.strict_mcp_config = true;
        let req = SpawnRequest {
            role: r,
            agent_name: "main-1".into(),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/bin/caucus"),
                control_sock: PathBuf::from("/tmp/ctl.sock"),
            }),
            ..SpawnRequest::default()
        };
        let panel = PanelId::new();
        let args = args_of(&build_command(&req, panel));
        let caucus = crate::mcp::serve::mcp_config_json(
            std::path::Path::new("/bin/caucus"),
            std::path::Path::new("/tmp/ctl.sock"),
            panel,
        );
        assert_eq!(
            args[args.len() - 3..],
            [
                "--mcp-config".to_string(),
                caucus.to_string(),
                "/srv/gate/main.json".to_string()
            ]
        );
        assert_eq!(args.iter().filter(|a| *a == "--mcp-config").count(), 1);
    }

    /// codex cannot enforce a tool restriction, so a restricting role does
    /// not spawn on it — natively or through a backend override.
    #[test]
    fn a_tool_restricting_role_does_not_spawn_on_codex() {
        let mut r = role();
        r.tools = Some(Vec::new());
        let overridden = SpawnRequest {
            role: r.clone(),
            agent_name: "x-1".into(),
            agent_cli_override: Some(AgentCli::Codex),
            ..SpawnRequest::default()
        };
        assert!(spawn(&overridden).is_err());
        r.agent_cli = AgentCli::Codex;
        let native = SpawnRequest {
            role: r.clone(),
            agent_name: "x-1".into(),
            ..SpawnRequest::default()
        };
        assert!(spawn(&native).is_err());
        let claude = SpawnRequest {
            role: r,
            agent_name: "x-1".into(),
            agent_cli_override: Some(AgentCli::Claude),
            ..SpawnRequest::default()
        };
        assert!(spawn(&claude).is_ok());
    }

    /// The main worker's caucus server is registered inline, naming the
    /// panel it serves.
    #[test]
    fn claude_argv_includes_mcp_config_when_set() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "main-1".into(),
            caucus_mcp: Some(CaucusMcp {
                caucus_bin: PathBuf::from("/bin/caucus"),
                control_sock: PathBuf::from("/tmp/ctl.sock"),
            }),
            ..SpawnRequest::default()
        };
        let panel = PanelId::new();
        let args = args_of(&build_command(&req, panel));
        let at = args.iter().position(|a| a == "--mcp-config").unwrap();
        let config: serde_json::Value = serde_json::from_str(&args[at + 1]).unwrap();
        let server_args = &config["mcpServers"]["caucus"]["args"];
        assert_eq!(server_args[3], "--caller");
        assert_eq!(server_args[4], panel.to_string());
    }

    #[test]
    fn claude_argv_omits_mcp_config_by_default() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "backend-1".into(),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert!(!args_of(&cmd).contains(&"--mcp-config".to_string()));
    }

    #[test]
    fn claude_argv_includes_resume_when_set() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            claude_session: ClaudeSession::Resume("conv-9f3a".into()),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        let args = args_of(&cmd);
        assert!(
            args.windows(2).any(|w| w == ["--resume", "conv-9f3a"]),
            "claude argv must carry --resume <id>: {args:?}"
        );
    }

    /// A new conversation is named on the argv instead of resumed.
    #[test]
    fn claude_argv_names_a_new_conversation() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            ..SpawnRequest::default()
        };
        let args = args_of(&build_command(&req, PanelId::new()));
        assert!(!args.contains(&"--resume".to_string()));
        assert!(
            args.windows(2)
                .any(|w| w == ["--session-id", req.claude_session.id()]),
            "{args:?}"
        );
    }

    /// codex has no standard resume flag — a set `claude_session` must be
    /// ignored, not leaked onto its argv.
    #[test]
    fn codex_ignores_the_claude_session() {
        let mut r = role();
        r.agent_cli = AgentCli::Codex;
        r.model = None;
        let req = SpawnRequest {
            role: r,
            agent_name: "x".into(),
            claude_session: ClaudeSession::Resume("conv-xyz".into()),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        let args = args_of(&cmd);
        assert!(
            !args.contains(&"--resume".to_string()),
            "codex must ignore claude_session: {args:?}"
        );
        assert!(!args.contains(&"conv-xyz".to_string()));
    }

    /// A claude agent's manifest holds its conversation — resumed or new —
    /// before its first turn ends; codex runs none, so its manifest names none.
    #[test]
    fn a_claude_manifest_names_its_conversation_from_the_start() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            claude_session: ClaudeSession::Resume("conv-9f3a".into()),
            ..SpawnRequest::default()
        };
        let outcome = spawn(&req).unwrap();
        assert_eq!(outcome.manifest.claude_session_id(), Some("conv-9f3a"));
        assert_eq!(outcome.manifest.resumable_session_id(), Some("conv-9f3a"));

        let fresh = SpawnRequest {
            claude_session: ClaudeSession::new_conversation(),
            ..req.clone()
        };
        let outcome = spawn(&fresh).unwrap();
        assert_eq!(
            outcome.manifest.claude_session_id(),
            Some(fresh.claude_session.id())
        );
        // No turn yet: nothing on disk for `--resume` to continue.
        assert_eq!(outcome.manifest.resumable_session_id(), None);

        let codex = SpawnRequest {
            agent_cli_override: Some(AgentCli::Codex),
            ..req
        };
        let outcome = spawn(&codex).unwrap();
        assert_eq!(outcome.manifest.claude_session_id(), None);
    }

    #[test]
    fn caucus_env_is_injected() {
        let sock = PathBuf::from("/tmp/caucus.sock");
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            sock_path: Some(sock.clone()),
            session_dir: PathBuf::from("/repo/.caucus/sessions/S1"),
            ..SpawnRequest::default()
        };
        let panel_id = PanelId::new();
        let cmd = build_command(&req, panel_id);
        assert_eq!(
            cmd.env.get("CAUCUS_PANEL_ID").map(String::as_str),
            Some(panel_id.to_string().as_str())
        );
        assert_eq!(
            cmd.env.get("CAUCUS_SESSION_ID").map(String::as_str),
            Some(req.session_id.to_string().as_str())
        );
        assert_eq!(
            cmd.env.get("CAUCUS_SOCK").map(String::as_str),
            Some("/tmp/caucus.sock")
        );
        assert_eq!(
            cmd.env.get("CAUCUS_SESSION_DIR").map(String::as_str),
            Some("/repo/.caucus/sessions/S1")
        );
        let this_build = std::env::current_exe().unwrap();
        assert_eq!(
            cmd.env.get("CAUCUS_BIN").map(String::as_str),
            this_build.to_str()
        );
    }

    /// A panel's hooks run the caucus that serves it: this build here, the
    /// host's own on a sub-host.
    #[test]
    fn caucus_bin_names_the_build_that_serves_the_panel() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            sock_path: Some(PathBuf::from("/tmp/daemon.sock")),
            caucus_bin: Some(PathBuf::from("/home/u/.caucus/bin/caucus")),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert_eq!(
            cmd.env.get("CAUCUS_BIN").map(String::as_str),
            Some("/home/u/.caucus/bin/caucus")
        );
    }

    /// `CAUCUS_HOOK_REPLY=1` reaches exactly one spawn shape: the claude
    /// **main** panel with a signal socket. A claude sub panel, a codex main
    /// panel, and a main panel without a socket all spawn without it — their
    /// hooks post today's fire-and-forget wire line, byte for byte.
    #[test]
    fn hook_reply_env_is_injected_for_the_claude_main_panel_only() {
        let sock = PathBuf::from("/tmp/caucus.sock");
        let main_mcp = || {
            Some(CaucusMcp {
                caucus_bin: PathBuf::from("caucus"),
                control_sock: PathBuf::from("/tmp/caucus-control.sock"),
            })
        };

        let claude_main = SpawnRequest {
            role: role(),
            agent_name: "main".into(),
            sock_path: Some(sock.clone()),
            caucus_mcp: main_mcp(),
            ..SpawnRequest::default()
        };
        assert_eq!(
            build_command(&claude_main, PanelId::new())
                .env
                .get("CAUCUS_HOOK_REPLY")
                .map(String::as_str),
            Some("1")
        );

        let claude_sub = SpawnRequest {
            role: role(),
            agent_name: "reviewer-r1".into(),
            sock_path: Some(sock.clone()),
            ..SpawnRequest::default()
        };
        assert!(
            !build_command(&claude_sub, PanelId::new())
                .env
                .contains_key("CAUCUS_HOOK_REPLY"),
            "a sub panel never asks for a reply"
        );

        let mut codex_role = role();
        codex_role.agent_cli = AgentCli::Codex;
        codex_role.model = None;
        let codex_main = SpawnRequest {
            role: codex_role,
            agent_name: "main".into(),
            sock_path: Some(sock),
            caucus_mcp: main_mcp(),
            ..SpawnRequest::default()
        };
        assert!(
            !build_command(&codex_main, PanelId::new())
                .env
                .contains_key("CAUCUS_HOOK_REPLY"),
            "codex has no Stop hook to reply to"
        );

        let sockless_main = SpawnRequest {
            role: role(),
            agent_name: "main".into(),
            caucus_mcp: main_mcp(),
            ..SpawnRequest::default()
        };
        assert!(
            !build_command(&sockless_main, PanelId::new())
                .env
                .contains_key("CAUCUS_HOOK_REPLY"),
            "no signal socket, nothing to reply on"
        );
    }

    #[test]
    fn caucus_session_dir_omitted_when_unset() {
        // Empty session_dir (test/default) must not inject the var, mirroring
        // how an empty repo_root leaves the cwd unset.
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert!(!cmd.env.contains_key("CAUCUS_SESSION_DIR"));
    }

    #[test]
    fn worktree_path_becomes_command_cwd() {
        let wt = PathBuf::from("/repo/.caucus/worktrees/s-backend-1");
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            worktree_path: Some(wt.clone()),
            repo_root: PathBuf::from("/repo"),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        // A worktree wins over the repo root.
        assert_eq!(cmd.cwd.as_deref(), Some(wt.as_path()));
    }

    #[test]
    fn repo_root_becomes_cwd_without_a_worktree() {
        // No worktree (the main worker, or a worktree=false sub-agent): the cwd
        // must be the session repo root, not `None` — an unset cwd makes
        // portable-pty spawn the child in `$HOME`.
        let repo = PathBuf::from("/repo");
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            worktree_path: None,
            repo_root: repo.clone(),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert_eq!(cmd.cwd.as_deref(), Some(repo.as_path()));
    }

    #[test]
    fn empty_repo_root_leaves_cwd_unspecified() {
        // The default/test boundary: no worktree and an empty repo root leaves
        // the cwd `None` rather than an empty path.
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            worktree_path: None,
            repo_root: PathBuf::new(),
            ..SpawnRequest::default()
        };
        let cmd = build_command(&req, PanelId::new());
        assert_eq!(cmd.cwd, None);
    }

    #[test]
    fn spawn_yields_consistent_panel_id() {
        let req = SpawnRequest {
            role: role(),
            agent_name: "x".into(),
            ..SpawnRequest::default()
        };
        let outcome = spawn(&req).unwrap();
        assert_eq!(outcome.panel_id, outcome.manifest.panel_id);
        assert_eq!(
            outcome
                .command
                .env
                .get("CAUCUS_PANEL_ID")
                .map(String::as_str),
            Some(outcome.panel_id.to_string().as_str())
        );
    }
}
