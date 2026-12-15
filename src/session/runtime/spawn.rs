use super::*;
use crate::agent::lane_event::{LaneEvent, LaneEventKind};
use crate::agent::manifest::{self};
use crate::agent::spawn::{CaucusMcp, ClaudeSession, SpawnRequest};
use crate::mcp::McpError;
use crate::panel::lifecycle;
use crate::render::Layout;
use crate::role::registry::{Admission, RoleRejected, SpawnOverrides};
use crate::role::spec::{AgentCli, RoleSpec};
use crate::session::id::{AgentId, PanelId};
use crate::worktree::cleanup::{CleanupJob, WorktreeOwner};
use crate::worktree::manager::{
    WorktreeHandle, WorktreeRequest, create as create_worktree, role_worktree_stem,
};
use anyhow::{Context, Result};
use std::path::PathBuf;
use tracing::warn;

/// Arguments to the shared [`Multiplexer::spawn_panel_inner`] path. Bundling
/// them keeps the function arity sane as the spawn surface grows (worktree
/// branch + resume id for `caucus resume`).
pub(super) struct SpawnPanelOpts {
    pub(super) role: String,
    pub(super) agent_cli: Option<AgentCli>,
    pub(super) model: Option<String>,
    pub(super) worktree_path: Option<PathBuf>,
    pub(super) worktree_branch: Option<String>,
    pub(super) resume_session_id: Option<String>,
    /// Inline system prompt for a free-form role (`docs/design.md` §6). When
    /// `Some`, it *is* the role's instructions and replaces the spec's prompt
    /// template; when `None`, the template is resolved as before.
    pub(super) inline_prompt: Option<String>,
    /// caucus MCP server registration — set only for the main worker panel, so
    /// it can drive the sub-agents. `None` for every sub-agent panel.
    pub(super) caucus_mcp: Option<CaucusMcp>,
    /// The `hosts.toml` sub-host the panel runs on; `None` runs it here.
    pub(super) host: Option<String>,
}

/// A panel [`Multiplexer::launch`] started and [`Multiplexer::land`] has not
/// put on screen.
pub(super) struct Launched {
    panel: lifecycle::Panel,
    manifest: crate::agent::AgentManifest,
    worktree_branch: Option<String>,
}

impl Launched {
    /// The pid of the claude it started on this machine, which is read
    /// before the panel lands.
    pub(super) fn claude_here(&self) -> Option<u32> {
        match &self.panel.pty {
            crate::pty::Pty::Local(pty) if self.manifest.agent_cli == AgentCli::Claude => {
                // A spawned child always has one; pid 0 reads as no process.
                Some(pty.pid().unwrap_or(0))
            }
            _ => None,
        }
    }
}

/// What [`Multiplexer::restart_launch`] brings a panel back as.
pub(super) struct RestartPlan {
    old: PanelId,
    resumed: bool,
    pub(super) opts: SpawnPanelOpts,
}

/// A panel torn down for its restart, until its replacement lands or is
/// refused.
pub(super) struct Restarted {
    old: PanelId,
    orphan: DetachedPanel,
    resumed: bool,
}

/// The worktree a [`Multiplexer::detach_panel`] left behind, for the caller to
/// dispose of: `kill_panel` retires it for deletion, `restart_panel` reuses it
/// in place on success and retires it if the replacement spawn fails — every
/// path disposes of it. `worktree_path` is `None` for a panel sharing the main
/// checkout.
#[derive(Clone)]
struct DetachedPanel {
    /// The sub-host the panel ran on, which its worktree is on.
    host: Option<String>,
    worktree_path: Option<PathBuf>,
    worktree_branch: Option<String>,
    /// The agent that occupied the panel. Carried out of the detach because the
    /// detach itself drops the manifest from the live map, and whoever disposes
    /// of the worktree still has to credit its removal to this agent's timeline
    /// (`worktree::cleanup::WorktreeOwner`).
    agent_id: AgentId,
    /// The ended turns of its sub-host lane whose fetch had not landed
    /// ([`super::hosts::Hosts::take_unrecorded_turns`]); whoever fetches the
    /// branch next records them.
    unrecorded_turns: Vec<Option<String>>,
}

/// A worktree no panel holds any more, for [`Multiplexer::dispose_worktrees`].
pub(super) struct Orphan {
    /// The sub-host it is on; `None` is this machine.
    pub(super) host: Option<String>,
    pub(super) path: PathBuf,
    pub(super) branch: Option<String>,
    /// The agent that worked in it. Its branch holds that agent's commits and
    /// is kept; with no agent, the branch holds nothing and goes too.
    pub(super) owner: Option<AgentId>,
    /// The ended turns of the owner's sub-host lane not yet recorded, for
    /// the fetch that follows the removal to record.
    pub(super) unrecorded_turns: Vec<Option<String>>,
}

impl DetachedPanel {
    /// Its worktree, which no panel holds any more.
    fn orphan(&self) -> Option<Orphan> {
        Some(Orphan {
            host: self.host.clone(),
            path: self.worktree_path.clone()?,
            branch: self.worktree_branch.clone(),
            owner: Some(self.agent_id),
            unrecorded_turns: self.unrecorded_turns.clone(),
        })
    }
}

impl Restarted {
    /// The old panel's worktree, which no panel holds until the replacement
    /// lands.
    pub(super) fn orphan(&self) -> Option<Orphan> {
        self.orphan.orphan()
    }
}

impl Orphan {
    /// A worktree made for a panel that never launched.
    pub(super) fn unworked(host: Option<String>, handle: WorktreeHandle) -> Self {
        Self {
            host,
            path: handle.path,
            branch: Some(handle.branch),
            owner: None,
            unrecorded_turns: Vec::new(),
        }
    }
}

/// What [`Multiplexer::relaunch_plan`] brings a recorded panel back on.
pub(crate) struct Relaunch {
    pub(crate) agent_cli: Option<AgentCli>,
    pub(crate) model: Option<String>,
    /// It runs claude, which starts only where caucus's hooks are installed.
    pub(crate) claude: bool,
    /// The conversation it continues. Only claude resumes one: on any other
    /// backend the panel starts fresh, and is owed what it was sent.
    pub(crate) resume: Option<String>,
}

impl Multiplexer {
    /// Spawn a panel for `role`, optionally with a CLI/model override and a
    /// pre-created worktree.
    ///
    /// Returns the new panel id. Single owner of panel creation: delegates to
    /// `panel::lifecycle::spawn` (Invariant I-5) and persists a fresh manifest
    /// via `agent::manifest::write` (Invariant I-2).
    pub fn spawn_panel(
        &mut self,
        role: &str,
        agent_cli: Option<AgentCli>,
        model: Option<String>,
        worktree_path: Option<PathBuf>,
    ) -> Result<PanelId> {
        let id = self.spawn_panel_inner(SpawnPanelOpts {
            role: role.to_owned(),
            agent_cli,
            model,
            worktree_path,
            worktree_branch: None,
            resume_session_id: None,
            inline_prompt: None,
            caucus_mcp: None,
            host: None,
        })?;
        self.persist_record();
        Ok(id)
    }

    /// Spawn the main worker panel (`docs/design.md` §0 #4, #10).
    ///
    /// `agent_cli` selects the main worker's backend — `None` or
    /// `Some(Claude)` is the default Claude Code main worker; `Some(Codex)`
    /// runs codex as the orchestrator. Either way the main worker is registered
    /// with the caucus MCP server so it can drive the sub-agent panels through
    /// the caucus MCP tools (claude via `--mcp-config`, codex via
    /// `-c mcp_servers.caucus.*`). `caucus_bin` is the absolute path of the
    /// running `caucus` binary so the `mcp-serve` child is the exact same build.
    pub fn spawn_main_panel(
        &mut self,
        role: &str,
        caucus_bin: &std::path::Path,
        agent_cli: Option<AgentCli>,
    ) -> Result<PanelId> {
        let id = self.spawn_main_panel_resume(role, caucus_bin, None, agent_cli)?;
        self.persist_record();
        Ok(id)
    }

    /// Spawn the main worker panel, optionally resuming its prior Claude
    /// conversation via `resume_session_id` (`caucus resume`). `agent_cli`
    /// selects the backend (see [`Multiplexer::spawn_main_panel`]). The record
    /// is *not* persisted here — the resume path persists once, after the whole
    /// roster is rebuilt.
    pub fn spawn_main_panel_resume(
        &mut self,
        role: &str,
        caucus_bin: &std::path::Path,
        resume_session_id: Option<String>,
        agent_cli: Option<AgentCli>,
    ) -> Result<PanelId> {
        let caucus_mcp = CaucusMcp {
            caucus_bin: caucus_bin.to_path_buf(),
            control_sock: self.control_sock_path.clone(),
        };
        let id = self.spawn_panel_inner(SpawnPanelOpts {
            role: role.to_owned(),
            agent_cli,
            model: None,
            worktree_path: None,
            worktree_branch: None,
            resume_session_id,
            inline_prompt: None,
            caucus_mcp: Some(caucus_mcp),
            host: None,
        })?;
        // The main worker panel is caucus's round-delivery target.
        self.main_panel_id = Some(id);
        Ok(id)
    }

    /// Spawn a panel restoring a prior agent — used by `caucus resume` — or, on
    /// the live `spawn_role` path, an ad-hoc panel carrying an inline system
    /// prompt. The record is *not* persisted here; the resume path persists
    /// once after the full roster is rebuilt.
    ///
    /// `inline_prompt`, when `Some`, becomes the role's system prompt and
    /// replaces the spec's prompt template (`docs/design.md` §6); `None` keeps
    /// the template-resolved prompt. The resume path passes `None` (a restored
    /// agent keeps its preset role's prompt). `host` names the sub-host to run
    /// the panel on (`None`: this machine).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_panel_resume(
        &mut self,
        role: &str,
        agent_cli: Option<AgentCli>,
        model: Option<String>,
        worktree_path: Option<PathBuf>,
        worktree_branch: Option<String>,
        resume_session_id: Option<String>,
        inline_prompt: Option<String>,
        host: Option<String>,
    ) -> Result<PanelId> {
        self.spawn_panel_inner(SpawnPanelOpts {
            role: role.to_owned(),
            agent_cli,
            model,
            worktree_path,
            worktree_branch,
            resume_session_id,
            inline_prompt,
            caucus_mcp: None,
            host,
        })
    }

    /// Shared spawn path, run to its end here: only where no event loop
    /// runs yet (startup, a resume) or where no claude starts here. A claude
    /// spawn on the event loop goes through [`Multiplexer::begin_spawn`].
    fn spawn_panel_inner(&mut self, opts: SpawnPanelOpts) -> Result<PanelId> {
        if self.claude_here(&opts) {
            self.claude.version.wait().map_err(|why| {
                anyhow::anyhow!("cannot start claude for role '{}': {why}", opts.role)
            })?;
        }
        let role = opts.role.clone();
        let launched = self.launch(opts)?;
        if let Some(pid) = launched.claude_here()
            && let Err(why) = self.claude.read_here(pid)
        {
            self.drop_launched(launched);
            anyhow::bail!("cannot start claude for role '{role}': {why}");
        }
        Ok(self.land(launched))
    }

    /// Start probing the `claude` on `PATH` on a worker thread, so a claude
    /// spawn finds the answer waiting.
    pub(crate) fn probe_claude_version(&mut self) {
        self.claude.version.ask();
    }

    /// Whether `opts` launches a claude on this machine: one that waits for
    /// the version probe before it launches and is read once it has.
    pub(super) fn claude_here(&self, opts: &SpawnPanelOpts) -> bool {
        opts.host.is_none()
            && self
                .admitted_spec(
                    &opts.role,
                    opts.agent_cli,
                    opts.model.as_deref(),
                    opts.inline_prompt.is_some(),
                )
                .is_ok_and(|spec| opts.agent_cli.unwrap_or(spec.agent_cli) == AgentCli::Claude)
    }

    /// `role`'s spec as admitted: a known preset's, or the generic `worker`
    /// defaults under an ad-hoc label.
    fn admitted_spec(
        &self,
        role: &str,
        agent_cli: Option<AgentCli>,
        model: Option<&str>,
        inline_prompt: bool,
    ) -> Result<RoleSpec, RoleRejected> {
        Ok(
            match self.admit_role(role, agent_cli, model, inline_prompt)? {
                Admission::Registered(s) => s.clone(),
                Admission::AdHoc => self.generic_role_spec(role),
            },
        )
    }

    /// Launch a panel: its PTY runs, and it is not on screen yet
    /// ([`Multiplexer::land`]). Shared by every spawn path. `caucus_mcp` is
    /// set only for the main worker panel; `worktree_branch` /
    /// `resume_session_id` only on the resume path.
    pub(super) fn launch(&mut self, opts: SpawnPanelOpts) -> Result<Launched> {
        let SpawnPanelOpts {
            role,
            agent_cli,
            model,
            worktree_path,
            worktree_branch,
            resume_session_id,
            inline_prompt,
            caucus_mcp,
            host,
        } = opts;

        // A sub-host panel runs in the host's checkout (or a worktree made
        // there) and reaches the signal socket, session dir and caucus binary
        // of that host's daemon.
        let role = role.as_str();
        let remote = host
            .as_deref()
            .map(|name| self.remote_target(name))
            .transpose()?;

        // `role` is a free-form label (`docs/design.md` §6): a known preset
        // reuses its spec (tool allowlist + permission mode), any other name is
        // an ad-hoc role built on the generic `worker` defaults under that
        // label. So the main worker is never limited to the fixed roster — it
        // names a role on the fly and defines it with an inline prompt. A
        // closed role set refuses both, and any override of a registered role;
        // every spawn path passes here, so none can bypass it.
        let mut spec =
            self.admitted_spec(role, agent_cli, model.as_deref(), inline_prompt.is_some())?;

        // A role's MCP config is a file on this host, named relative to the
        // repo root: resolve it here, where a worktree cwd cannot change what
        // it names, and refuse a sub-host, where it does not exist.
        if let Some(path) = &spec.mcp_config {
            if remote.is_some() {
                anyhow::bail!(
                    "role '{role}' names an MCP config file on this host; it cannot run on a sub-host"
                );
            }
            let path = self.session.repo_path.join(path);
            if !path.is_file() {
                anyhow::bail!("role '{role}': MCP config {} not found", path.display());
            }
            spec.mcp_config = Some(path);
        }

        // The role's system prompt. An inline prompt (a free-form role's
        // instructions) wins outright and replaces the template; otherwise the
        // spec's template is resolved. Resolving is fallible I/O kept here so
        // build_command stays infallible — embedded defaults resolve without
        // disk; a missing user template fails the spawn with a clear error
        // rather than spawning an agent silently stripped of its role guidance.
        let system_prompt = match inline_prompt {
            Some(p) => Some(p),
            None => {
                crate::role::prompt::resolve(&spec.system_prompt_template, &self.session.repo_path)
                    .with_context(|| {
                        format!(
                            "resolve system prompt '{}' for role '{role}'",
                            spec.system_prompt_template
                        )
                    })?
            }
        };

        // A claude runs in Hook mode for life: its hooks must report its
        // submits, turns and local commands from its first byte.
        if agent_cli.unwrap_or(spec.agent_cli) == AgentCli::Claude {
            if let Err(why) = self.claude_hooks(remote.as_ref()) {
                anyhow::bail!("cannot start claude for role '{role}': {why}");
            }
            if remote.is_none() && !self.claude.version.proven() {
                anyhow::bail!(
                    "cannot start claude for role '{role}': its version is not yet known"
                );
            }
        }

        let count = self.role_counts.entry(role.to_string()).or_insert(0);
        *count += 1;
        let agent_name = format!("{role}-{count}");

        let (repo_root, session_dir, sock_path, caucus_bin) = match &remote {
            None => (
                self.session.repo_path.clone(),
                self.session.root_dir.clone(),
                self.sock_path.clone(),
                None,
            ),
            Some(target) => (
                target.repo.dir.clone(),
                target.info.session_dir.clone(),
                target.info.signal_sock.clone(),
                Some(target.info.caucus_bin.clone()),
            ),
        };
        let request = SpawnRequest {
            session_id: self.session.id,
            role: spec,
            agent_name,
            agent_cli_override: agent_cli,
            model_override: model,
            worktree_path: worktree_path.clone(),
            repo_root,
            session_dir,
            sock_path: Some(sock_path),
            // Panels are non-interactive for the agent's own prompts; the
            // role's tool restriction is the boundary (`SpawnRequest` doc).
            skip_permissions: true,
            claude_session: match resume_session_id {
                Some(id) => ClaudeSession::Resume(id),
                None => ClaudeSession::new_conversation(),
            },
            system_prompt,
            caucus_mcp,
            caucus_bin,
        };

        // Provisional layout: compute the slot the new panel will occupy so
        // its PTY is sized correctly from the first byte.
        let mut ids: Vec<PanelId> = self.panels.iter().map(|p| p.id).collect();
        let outcome = crate::agent::spawn::spawn(&request)
            .map_err(|e| anyhow::anyhow!("agent spawn: {e}"))?;

        ids.push(outcome.panel_id);
        let provisional = Layout::reflow(&ids, self.area, self.layout_mode);
        let rect = provisional.rect_of(outcome.panel_id).unwrap_or(self.area);

        let panel = lifecycle::spawn(
            &request,
            outcome.command,
            outcome.panel_id,
            outcome.manifest.agent_id,
            rect,
            &self.config.settings,
            remote.as_ref().map(|target| &target.repo.link),
        )?;
        let mut manifest = outcome.manifest;
        manifest.worktree_path = worktree_path;
        Ok(Launched {
            panel,
            manifest,
            worktree_branch,
        })
    }

    /// Put a launched panel on screen.
    ///
    /// Persist the manifest (Invariant I-2) once the panel has joined, so its
    /// first write already names the host it runs on. A worktree panel opens
    /// its timeline with the worktree it owns: the directory already exists by
    /// now (`create_role_worktree` ran before the spawn), so the event is a
    /// fact at the manifest's first write rather than an intention recorded
    /// earlier and hoped for.
    pub(super) fn land(&mut self, launched: Launched) -> PanelId {
        let Launched {
            panel,
            manifest,
            worktree_branch,
        } = launched;
        let panel_id = panel.id;
        let created = manifest
            .worktree_path
            .clone()
            .map(|path| LaneEvent::now(LaneEventKind::WorktreeCreated { path }));
        self.install_panel(panel, manifest, worktree_branch);
        if let Some(mf) = self.manifests.get_mut(&panel_id)
            && let Err(err) = manifest::write(mf, &self.session.root_dir, created)
        {
            warn!(panel = %panel_id, error = %err, "manifest write failed");
        }
        panel_id
    }

    /// Kill a launched panel that will not land.
    pub(super) fn drop_launched(&mut self, launched: Launched) {
        let mut panel = launched.panel;
        if let Err(err) = lifecycle::kill(&mut panel) {
            warn!(panel = %panel.id, error = %err, "a refused panel's kill failed");
        }
    }

    /// Take over `manifest`'s panel, which `link`'s host still runs for this
    /// session from before this caucus started (`caucus resume`). The agent
    /// keeps its manifest, its panel id and its worktree.
    pub(super) fn adopt_panel(
        &mut self,
        link: &crate::host::HostLink,
        manifest: AgentManifest,
        worktree_branch: Option<String>,
    ) -> Result<PanelId> {
        let mut ids: Vec<PanelId> = self.panels.iter().map(|p| p.id).collect();
        ids.push(manifest.panel_id);
        let rect = Layout::reflow(&ids, self.area, self.layout_mode)
            .rect_of(manifest.panel_id)
            .unwrap_or(self.area);
        let panel = lifecycle::adopt(&manifest, rect, &self.config.settings, link)?;
        let panel_id = panel.id;
        self.install_panel(panel, manifest, worktree_branch);
        Ok(panel_id)
    }

    /// Put a panel just created by `panel::lifecycle` on screen, with its
    /// agent's manifest. Every panel joins here, so this is where a panel
    /// that was owed task envelopes while away gets them looked up again.
    pub(super) fn install_panel(
        &mut self,
        mut panel: Panel,
        mut manifest: AgentManifest,
        worktree_branch: Option<String>,
    ) {
        let panel_id = panel.id;
        manifest.host = panel.pty.host().map(str::to_owned);
        // Turn-segmented capture spills to `<session>/panels/<panel>.log`
        // (`docs/design.md` §8.5).
        panel.set_capture_log_path(
            self.session
                .root_dir
                .join("panels")
                .join(format!("{panel_id}.log")),
        );
        self.manifests.insert(panel_id, manifest);

        // Remember the worktree branch — the branch persists across shutdown
        // and is what `caucus resume` re-attaches a worktree on.
        if let Some(branch) = worktree_branch {
            self.worktree_branches.insert(panel_id, branch);
        }

        self.panels.push(panel);
        self.outbox_recheck();
        if self.focus.focused().is_none() {
            self.focus.set_focus(Some(panel_id));
        }
        self.rebuild_layout_tree();
    }

    /// Kill a panel: tear down the PTY, drop it from the registry, enqueue any
    /// worktree for cleanup, and reflow (`docs/design.md` §5).
    ///
    /// Single owner of panel destruction (Invariant I-5). The registry removal
    /// itself lives in `Multiplexer::detach_panel`; `kill_panel` is the
    /// disposition that *deletes* the detached worktree. [`Multiplexer::restart_panel`]
    /// is the other disposition — it *reuses* the worktree in place.
    ///
    /// The MAIN worker panel cannot be killed here, mirroring
    /// [`Multiplexer::restart_panel`]: it owns the MCP control channel and is
    /// caucus's round-delivery target, so tearing it down through the tool
    /// surface (`kill_panel` over MCP / the control socket) would orphan the
    /// caller and wedge round delivery. Guarding the single owner protects every
    /// kill entry at once. Whole-session teardown does not pass through here —
    /// `shutdown` kills all panels, main included, via `lifecycle::kill`.
    pub fn kill_panel(&mut self, panel_id: PanelId) -> Result<()> {
        if self.main_panel_id == Some(panel_id) {
            anyhow::bail!("cannot kill the main worker panel");
        }
        let detached = self.detach_panel(panel_id)?;
        self.retire_worktree(&detached);
        self.close_tasks_of(panel_id, "was killed");
        Ok(())
    }

    /// Retire a detached panel's worktree: reclaim the checked-out directory
    /// while KEEPING its branch — the branch holds the sub-agent's commits and
    /// `caucus resume` re-attaches a fresh worktree on it.
    ///
    /// Every exit path that leaves a panel's worktree ownerless — a
    /// [`Self::kill_panel`], or a [`Self::restart_panel`] that fails *after*
    /// its teardown — routes the orphan through here, so none can leak on disk.
    fn retire_worktree(&mut self, detached: &DetachedPanel) {
        self.dispose_worktrees(detached.orphan().into_iter().collect(), false);
    }

    /// Remove worktrees no panel holds any more — the one disposition every
    /// exit path uses (a kill, a failed restart or spawn, an aborted spawn,
    /// shutdown). Removal goes through the cleanup owner on the worktree's
    /// own machine (Invariant I-3), which commits uncommitted work onto the
    /// branch first (Invariant I-8); an [`Orphan::owner`] is credited with
    /// the removal, and a sub-host lane's branch, salvage commit included, is
    /// fetched back here.
    ///
    /// Local worktrees go on the cleanup queue, or are removed before this
    /// returns when `now` — on shutdown, whose runtime takes the queue's
    /// consumer down with it. Sub-host worktrees are removed by their daemon
    /// from a host task, which [`Self::close_hosts`] waits for.
    pub(super) fn dispose_worktrees(&mut self, orphans: Vec<Orphan>, now: bool) {
        let mut local = CleanupJob {
            repo_root: self.session.repo_path.clone(),
            worktree_paths: Vec::new(),
            branches_to_delete: Vec::new(),
            owners: Vec::new(),
            done: None,
        };
        for orphan in orphans {
            if let Some(host) = orphan.host.clone() {
                self.dispose_host_worktree(&host, orphan);
                continue;
            }
            match orphan.owner {
                // The cleanup worker records the removal on the agent's
                // behalf, from what actually happened (I-8 can refuse it).
                Some(agent_id) => local.owners.push(WorktreeOwner {
                    worktree: orphan.path.clone(),
                    session_root: self.session.root_dir.clone(),
                    agent_id,
                }),
                None => local.branches_to_delete.extend(orphan.branch),
            }
            local.worktree_paths.push(orphan.path);
        }
        if local.worktree_paths.is_empty() {
            return;
        }
        if now {
            let summary = crate::worktree::cleanup::run_blocking(&local);
            for (path, msg) in &summary.failed_worktrees {
                warn!(?path, %msg, "worktree cleanup failed");
            }
        } else if self.cleanup.enqueue(local).is_err() {
            warn!("worktree cleanup queue closed");
        }
    }

    /// Restart a sub-agent panel in place: tear it down and spawn a fresh agent
    /// that *resumes* the same conversation (`claude_session_id`) in the same
    /// worktree, under the same role / model / backend. Returns the NEW panel
    /// id (a fresh PTY is a fresh id).
    ///
    /// Unlike kill + `spawn_role`, this preserves the panel's worktree — the
    /// branch and its commits (and any uncommitted changes) stay checked out in
    /// place, so the new agent picks up exactly where the old one left off — and
    /// its agent session, so a wedged agent (OOM, a hung transport, a crashed
    /// CLI) comes back with its context intact.
    ///
    /// The MAIN worker panel cannot be restarted: it is the caller of this very
    /// tool and caucus's round-delivery target, so tearing it down mid-call
    /// would orphan the request. That is an error, not a silent no-op.
    pub fn restart_panel(&mut self, panel_id: PanelId) -> Result<PanelId> {
        let plan = self.restart_plan(panel_id)?;
        if self.claude_here(&plan.opts) {
            self.claude
                .version
                .wait()
                .map_err(|why| anyhow::anyhow!("cannot start claude: {why}"))?;
        }
        let (launched, restarted) = self.restart_launch(plan)?;
        if let Some(pid) = launched.claude_here()
            && let Err(why) = self.claude.read_here(pid)
        {
            self.restart_refused(launched, restarted);
            anyhow::bail!("cannot start claude: {why}");
        }
        Ok(self.restart_land(launched, restarted))
    }

    /// What `panel_id` restarts as; nothing is torn down yet.
    pub(super) fn restart_plan(&self, panel_id: PanelId) -> Result<RestartPlan> {
        if self.main_panel_id == Some(panel_id) {
            anyhow::bail!("cannot restart the main worker panel");
        }
        // The role label (not the agent_name) is what the spawn path wants —
        // it derives a fresh `role-N` name.
        let manifest = self
            .manifests
            .get(&panel_id)
            .ok_or_else(|| anyhow::anyhow!("no such panel: {panel_id}"))?;
        let role = manifest.role.clone();
        let relaunch = self.relaunch_plan(
            &role,
            manifest.agent_cli,
            manifest.model.clone(),
            manifest.resumable_session_id().map(str::to_string),
        );
        // A restarted panel stays on its host. A host that cannot take the
        // replacement now refuses the restart before the old panel is torn
        // down.
        let host = self
            .panels
            .iter()
            .find(|p| p.id == panel_id)
            .and_then(|p| p.pty.host().map(str::to_string));
        if let Some(host) = &host {
            self.remote_target(host)?;
        }
        Ok(RestartPlan {
            old: panel_id,
            resumed: relaunch.resume.is_some(),
            opts: SpawnPanelOpts {
                role,
                agent_cli: relaunch.agent_cli,
                model: relaunch.model,
                worktree_path: None,
                worktree_branch: None,
                resume_session_id: relaunch.resume,
                // A restarted panel keeps its preset role's prompt; the
                // inline prompt is a live-`spawn_role` concern only.
                inline_prompt: None,
                caucus_mcp: None,
                host,
            },
        })
    }

    /// Tear the old panel down and launch its replacement in its worktree.
    pub(super) fn restart_launch(&mut self, plan: RestartPlan) -> Result<(Launched, Restarted)> {
        let RestartPlan {
            old,
            resumed,
            mut opts,
        } = plan;
        // Tear down through the single owner. The worktree it leaves behind is
        // now ownerless and MUST reach a disposition on every exit path below:
        // success hands it to the replacement panel; a failed or refused
        // spawn must retire it (the old panel is already gone and
        // unpersisted), or it orphans on disk — a leaked directory no live
        // panel or resume record references.
        let detached = self.detach_panel(old)?;
        opts.worktree_path = detached.worktree_path.clone();
        opts.worktree_branch = detached.worktree_branch.clone();
        let restarted = Restarted {
            old,
            orphan: detached,
            resumed,
        };
        match self.launch(opts) {
            Ok(launched) => Ok((launched, restarted)),
            Err(err) => {
                self.restart_failed(restarted);
                Err(err)
            }
        }
    }

    /// The replacement will not land: kill it and retire the worktree.
    pub(super) fn restart_refused(&mut self, launched: Launched, restarted: Restarted) {
        self.drop_launched(launched);
        self.restart_failed(restarted);
    }

    /// Bringing up the replacement failed after the old panel was torn down.
    /// Retire the now-ownerless worktree (same disposition as a kill —
    /// directory reclaimed, branch + commits kept).
    fn restart_failed(&mut self, restarted: Restarted) {
        self.retire_worktree(&restarted.orphan);
        self.close_tasks_of(restarted.old, "could not be restarted");
    }

    /// Put the replacement on screen in the old panel's place.
    pub(super) fn restart_land(&mut self, launched: Launched, restarted: Restarted) -> PanelId {
        let Restarted {
            old,
            orphan,
            resumed,
        } = restarted;
        let new_id = self.land(launched);
        self.rebind_tasks(Some(old), new_id, resumed);
        // The worktree goes on under a new agent; the turns the old one left
        // unrecorded are still its own.
        if let (Some(host), Some(branch)) = (orphan.host, orphan.worktree_branch) {
            self.record_left_lane(&host, orphan.agent_id, branch, orphan.unrecorded_turns);
        }
        // The fresh PTY carries a fresh PanelId, but the panel is the same
        // logical round member. Re-key its membership so live rounds follow it
        // to the new id instead of dropping it as a vanished panel.
        self.remap_round_membership(old, new_id);
        // Persist the rebuilt roster now that the replacement panel is live.
        self.persist_record();
        new_id
    }

    /// Remove a panel from the live registry — the single owner of that
    /// transition (Invariant I-5): tear down its PTY, drop it from `panels` +
    /// `manifests` + the side maps, fix focus / zoom / the main-pointer, reflow,
    /// and persist the rebuilt roster.
    ///
    /// Returns the worktree the panel occupied (path + branch), if any, so the
    /// caller decides its fate rather than this function reaching into a shared
    /// queue: [`Multiplexer::kill_panel`] enqueues it for deletion,
    /// [`Multiplexer::restart_panel`] reuses it. This keeps the registry
    /// teardown in one place while leaving the worktree disposition explicit at
    /// each call site.
    fn detach_panel(&mut self, panel_id: PanelId) -> Result<DetachedPanel> {
        let Some(idx) = self.panels.iter().position(|p| p.id == panel_id) else {
            anyhow::bail!("no such panel: {panel_id}");
        };
        // Killed in place first: a kill that fails leaves the panel, its
        // tasks and its bookkeeping as they were, not half detached.
        lifecycle::kill(&mut self.panels[idx])?;
        let panel = self.panels.remove(idx);

        let detached = DetachedPanel {
            host: panel.pty.host().map(str::to_string),
            worktree_path: panel.worktree_path.clone(),
            worktree_branch: self.worktree_branches.remove(&panel_id),
            agent_id: panel.agent_id,
            unrecorded_turns: self.hosts.take_unrecorded_turns(panel_id),
        };
        self.manifests.remove(&panel_id);
        self.screen_scan_cache.remove(&panel_id);
        self.checked_branch_tips.remove(&panel_id);
        self.compose_since.remove(&panel_id);
        self.hooked_turns.remove(&panel_id);
        self.pasted_turn.remove(&panel_id);
        self.sends.forget(panel_id);
        self.lost_turn_probe.remove(&panel_id);

        // Keep `main_panel_id` an accurate invariant: it points to a live
        // panel or is None. Without this, killing main leaves it Some(stale),
        // so `poll_worker_watches` neither delivers (the gate resolves the id
        // to no live panel) nor drops the round (its drop arm fires only when
        // the id is None) — every due round would re-queue forever.
        if self.main_panel_id == Some(panel_id) {
            self.main_panel_id = None;
        }

        // Detaching the zoomed panel clears the zoom — the layout falls back to
        // the tiled arrangement rather than zooming a now-dead id.
        if self.zoom == Some(panel_id) {
            self.zoom = None;
        }

        // Refocus: keep focus valid after removal.
        if self.focus.focused() == Some(panel_id) {
            let next = self.panels.get(idx).or_else(|| self.panels.last());
            self.focus.set_focus(next.map(|p| p.id));
        }
        self.rebuild_layout_tree();
        self.persist_record();
        Ok(detached)
    }

    /// Arm the close-panel confirm prompt (`Ctrl-A x`) for the focused panel.
    ///
    /// The main worker panel is protected — it owns the MCP control channel and
    /// is the round-delivery target, so closing it is disallowed and the
    /// request is a no-op. With no focused panel it is also a no-op.
    pub(crate) fn arm_close_confirm(&mut self) {
        let Some(focused) = self.focus.focused() else {
            return;
        };
        if Some(focused) == self.main_panel_id {
            warn!(panel = %focused, "refusing to close the main worker panel");
            return;
        }
        self.pending_close = Some(focused);
        self.focus.set_confirm_open(true);
    }

    /// Confirm the pending close: kill the panel through [`Multiplexer::kill_panel`]
    /// (the single owner of panel destruction, Invariant I-5) and dismiss the
    /// prompt. The prompt is always dismissed, even if the kill fails.
    pub(crate) fn confirm_close(&mut self) {
        self.focus.set_confirm_open(false);
        if let Some(id) = self.pending_close.take()
            && let Err(err) = self.kill_panel(id)
        {
            warn!(panel = %id, error = %err, "close-panel failed");
        }
    }

    /// Cancel the pending close: dismiss the prompt, keep the panel.
    pub(crate) fn cancel_close(&mut self) {
        self.pending_close = None;
        self.focus.set_confirm_open(false);
    }

    /// How a panel of `role`, recorded running `agent_cli` / `model` in
    /// `conversation`, comes back (`caucus resume`, a restart, a sub-host's
    /// return): on what it last ran with. A closed role set takes no
    /// override, so there the record is only the role's spec when the panel
    /// spawned, and the role's current spec replaces it.
    pub(crate) fn relaunch_plan(
        &self,
        role: &str,
        agent_cli: AgentCli,
        model: Option<String>,
        conversation: Option<String>,
    ) -> Relaunch {
        let (agent_cli, model) = if self.config.roles.is_closed() {
            (None, None)
        } else {
            (Some(agent_cli), model)
        };
        let backend = agent_cli.or_else(|| self.config.roles.get(role).ok().map(|s| s.agent_cli));
        let claude = backend == Some(AgentCli::Claude);
        Relaunch {
            agent_cli,
            model,
            claude,
            resume: conversation.filter(|_| claude),
        }
    }

    /// Whether caucus's hooks are installed where a claude would start: on
    /// this machine, or on `remote` as its daemon reported.
    pub(super) fn claude_hooks(
        &self,
        remote: Option<&super::hosts::RemoteTarget>,
    ) -> Result<(), String> {
        match remote {
            None => self
                .claude_dir
                .as_deref()
                .ok_or_else(|| "$HOME is not set".to_owned())
                .and_then(crate::hook::check_installed),
            Some(target) => target
                .info
                .claude_hooks
                .clone()
                .map_err(|why| format!("on host {}: {why}", target.info.hostname)),
        }
    }

    /// On a resume, before anything is restored and before an event loop
    /// runs: whether every claude `record` brings back on this machine can
    /// start, its hooks installed and its version proven. A sub-host's are
    /// checked when its host connects ([`Multiplexer::poll_host_restores`]).
    pub(crate) fn check_resume_claude(
        &mut self,
        record: &crate::session::record::SessionRecord,
    ) -> Result<(), String> {
        let claude = record
            .panels
            .iter()
            .filter(|p| p.host.is_none())
            .any(|p| self.relaunch_plan(&p.role, p.agent_cli, None, None).claude);
        if claude {
            self.claude_hooks(None)?;
            self.claude.version.wait()?;
        }
        Ok(())
    }

    /// [`crate::role::registry::RoleRegistry::admit`] for a spawn of `role`.
    /// Called by `spawn_panel_inner` for every spawn, and earlier by the
    /// `spawn_role(worktree=true)` paths so a refused role creates no worktree.
    pub(crate) fn admit_role(
        &self,
        role: &str,
        agent_cli: Option<AgentCli>,
        model: Option<&str>,
        inline_prompt: bool,
    ) -> Result<Admission<'_>, RoleRejected> {
        self.config.roles.admit(
            role,
            SpawnOverrides {
                agent_cli,
                model,
                inline_prompt,
            },
        )
    }

    /// Spec for a free-form (non-preset) role label: the generic `worker`
    /// defaults — tool allowlist, permission mode, default backend — under the
    /// caller's `role` name (`docs/design.md` §6). The main worker pairs this
    /// with an inline `prompt` to invent a role on the fly without it being in
    /// any `roles.toml`.
    ///
    /// Derived from the live `worker` preset so a `roles.toml` override of
    /// `worker` carries through; falls back to a built-in generic spec only if
    /// `worker` was somehow removed from the registry (the embedded defaults
    /// make that practically impossible, but the fallback keeps the free-form
    /// path total — a label can never fail to resolve to a spec).
    pub(super) fn generic_role_spec(&self, role: &str) -> RoleSpec {
        let mut spec = self
            .config
            .roles
            .get("worker")
            .cloned()
            .unwrap_or_else(|_| RoleSpec {
                name: role.to_string(),
                description: "Ad-hoc sub-agent role.".to_string(),
                allowed_tools: ["Read", "Glob", "Grep", "Edit", "Write", "Bash", "TodoWrite"]
                    .iter()
                    .map(|t| (*t).to_string())
                    .collect(),
                permission_mode: "acceptEdits".to_string(),
                system_prompt_template: "roles/worker.md".to_string(),
                agent_cli: AgentCli::Claude,
                model: Some("sonnet".to_string()),
                tools: None,
                mcp_config: None,
                strict_mcp_config: false,
                skills: Vec::new(),
                reports_via: Default::default(),
            });
        // The label is the caller's, the defaults are worker's.
        spec.name = role.to_string();
        spec
    }

    /// Build the [`WorktreeRequest`] for a `spawn_role(worktree=true)` call —
    /// the cheap, event-loop-thread part of worktree creation (`docs/design.md`
    /// §5). The slow `git worktree add` is run from this request by
    /// [`Multiplexer::create_role_worktree`] (synchronous) or off-thread by
    /// [`Multiplexer::begin_spawn_role`] (the live socket path).
    ///
    /// The per-role sequence number that disambiguates the branch/path counts
    /// completed spawns (`role_counts`) **plus** spawns already in flight
    /// (`pending_spawns` for this role). Counting the in-flight ones is what
    /// keeps two concurrent same-role `spawn_role` calls from computing the same
    /// branch name and colliding on `git worktree add` — `role_counts` is only
    /// bumped later, when each deferred spawn actually launches its panel.
    pub(crate) fn role_worktree_request(&self, role: &str) -> WorktreeRequest {
        let inflight = self
            .pending_spawns
            .iter()
            .filter(|s| s.role == role)
            .count();
        let next = self.role_counts.get(role).copied().unwrap_or(0) + inflight + 1;
        let stem = role_worktree_stem(role);
        WorktreeRequest {
            repo_root: self.session.repo_path.clone(),
            session_id: self.session.id,
            role: role.to_string(),
            branch: Some(format!(
                "caucus/{}/{}-{}",
                session_suffix(self.session.id),
                stem,
                next
            )),
            base_ref: None,
            // Disambiguate concurrent worktrees for the same role with the
            // per-role spawn counter.
            name_override: Some(format!(
                "{}-{}-{}",
                session_suffix(self.session.id),
                stem,
                next,
            )),
        }
    }

    /// Raise the in-memory per-role spawn counter to a persisted high-water
    /// `floor` on resume. After [`restore_roster`](crate::tui) recounts panels
    /// from zero, `role_counts` reflects only the *surviving* panels — it
    /// under-counts whenever a panel was killed mid-session (leaving an index
    /// gap, or killing the highest index). Raising each role's counter to the
    /// persisted high-water mark makes the next `<role>-N` worktree branch index
    /// continue past every index ever assigned this session, so it cannot
    /// collide with a surviving (or orphaned) branch. A `max`, so a missing or
    /// pre-feature record (empty floor) degrades to the bare recount and never
    /// *lowers* a live counter.
    pub(crate) fn seed_role_counts_floor(&mut self, floor: &HashMap<String, usize>) {
        for (role, &high_water) in floor {
            let entry = self.role_counts.entry(role.clone()).or_insert(0);
            *entry = (*entry).max(high_water);
        }
    }

    /// Create an execute-phase worktree for a `spawn_role(worktree=true)` call,
    /// synchronously (`docs/design.md` §5). Single owner of worktree creation is
    /// `worktree::manager::create` (Invariant I-3). Used by the synchronous
    /// `spawn_role` trait method and tests; the live socket path defers the
    /// `git worktree add` off the event loop instead
    /// ([`Multiplexer::begin_spawn_role`]).
    pub(crate) fn create_role_worktree(&self, role: &str) -> Result<WorktreeHandle, McpError> {
        let req = self.role_worktree_request(role);
        create_worktree(&req).map_err(|err| McpError::Tool(format!("worktree create: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use crate::mcp::protocol::{ControlRequest, ControlResponse, Placement};
    use crate::session::id::PanelId;
    use crate::session::runtime::test_support::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    /// `spawn_role(worktree=true)` must not leak the worktree when the panel
    /// spawn fails. An unknown role no longer fails (it becomes an ad-hoc role
    /// on the worker defaults), so the deterministic failure is a *known* role
    /// whose `system_prompt_template` points at a missing user file:
    /// `create_role_worktree` creates the worktree, then `resolve` fails in
    /// `spawn_panel_inner` before any PTY launch — exactly the orphan path. The
    /// worktree must be enqueued for cleanup.
    #[tokio::test]
    async fn spawn_role_failure_does_not_leak_the_worktree() {
        use std::time::Duration;

        // A temp git repo so `git worktree add` succeeds.
        let tmp = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(tmp.path())
                .args(args)
                .output()
                .expect("run git");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "caucus-test"]);
        git(&["commit", "--allow-empty", "-q", "-m", "init"]);

        // A role whose system-prompt template is a non-embedded path that does
        // not exist on disk — `resolve` returns Err, failing the spawn after the
        // worktree is created.
        std::fs::create_dir_all(tmp.path().join(".caucus")).unwrap();
        std::fs::write(
            tmp.path().join(".caucus").join("roles.toml"),
            "[roles.bad-template]\n\
             description = \"missing template\"\n\
             allowed_tools = [\"Read\"]\n\
             permission_mode = \"default\"\n\
             system_prompt_template = \"roles/intentionally-missing.md\"\n",
        )
        .unwrap();

        let mut mux = mux(&tmp);
        let worktrees = tmp.path().join(".caucus").join("worktrees");

        let resp = mux.execute_control(ControlRequest::SpawnRole {
            role: "bad-template".into(),
            placement: Placement {
                host: None,
                worktree: true,
            },
            model: None,
            agent_cli: None,
            prompt: None,
        });
        assert!(
            matches!(resp, ControlResponse::Error { .. }),
            "a missing prompt template must fail the spawn: {resp:?}"
        );

        // Cleanup is a serial async queue — poll for the orphan's removal.
        let mut cleaned = false;
        for _ in 0..100 {
            let empty = std::fs::read_dir(&worktrees)
                .map(|mut d| d.next().is_none())
                .unwrap_or(true);
            if empty {
                cleaned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(cleaned, "orphan worktree must be enqueued for cleanup");

        mux.shutdown();
    }

    /// A closed role set refuses, through the MCP `spawn_role` path, an
    /// unregistered label (even a built-in preset), an inline prompt on a
    /// registered role, and a model other than the role's; none spawns a
    /// panel. With `worktree=true` the refusal comes before any worktree is
    /// attempted — this temp dir is no git repo, so a worktree attempt would
    /// have failed with a git error instead.
    #[tokio::test]
    async fn closed_role_set_refuses_spawn_role_outside_the_set() {
        let tmp = TempDir::new().unwrap();
        write_closed_roles(tmp.path());
        let mut mux = mux(&tmp);

        let spawn = |role: &str, worktree, model: Option<&str>, prompt: Option<&str>| {
            ControlRequest::SpawnRole {
                role: role.into(),
                placement: crate::mcp::protocol::Placement {
                    host: None,
                    worktree,
                },
                model: model.map(str::to_string),
                agent_cli: None,
                prompt: prompt.map(str::to_string),
            }
        };
        for (req, expected) in [
            (
                spawn("worker", false, None, None),
                "not in the closed role set",
            ),
            (
                spawn("worker", true, None, None),
                "not in the closed role set",
            ),
            (
                spawn("bl-daq", false, None, Some("be someone else")),
                "change its prompt",
            ),
            (
                spawn("bl-daq", true, Some("opus"), None),
                "change its model",
            ),
        ] {
            match mux.execute_control(req) {
                ControlResponse::Error { message } => assert!(
                    message.contains(expected),
                    "expected {expected:?} in {message:?}"
                ),
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
        assert!(mux.panels().is_empty(), "a refused spawn launches no panel");
    }

    /// A closed role set takes no override, so a restart relaunches a panel
    /// on its role's current spec, not the model it recorded: a role edited
    /// since the panel spawned does not refuse its own restart.
    #[tokio::test]
    async fn a_closed_roles_panel_restarts_on_its_current_spec() {
        let tmp = TempDir::new().unwrap();
        write_closed_roles(tmp.path());
        let mut mux = mux(&tmp);
        let Ok(id) = mux.spawn_panel("bl-daq", None, None, None) else {
            eprintln!("skipping: no agent CLI on PATH");
            return;
        };
        mux.manifests.get_mut(&id).unwrap().model = Some("opus".into());

        let restarted = mux.restart_panel(id).unwrap();
        assert_eq!(mux.manifests[&restarted].model.as_deref(), Some("sonnet"));
        mux.shutdown();
    }

    /// A claude is not started where caucus's hooks are not installed: its
    /// turns would be the screen's guess for life.
    #[tokio::test]
    async fn a_claude_without_caucus_hooks_is_not_started() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.claude_dir = Some(tmp.path().join("bare-claude-config"));
        let err = format!(
            "{:#}",
            mux.spawn_panel("reviewer", None, None, None).unwrap_err()
        );
        assert!(
            err.contains("cannot start claude for role 'reviewer'"),
            "{err}"
        );
        assert!(err.contains("caucus init --install-hook"), "{err}");
        assert!(mux.panels().is_empty());
        assert!(!mux.role_counts.contains_key("reviewer"));
    }

    /// A role naming an MCP config file that is not there fails its spawn
    /// with the resolved path, instead of a panel whose claude exits on it.
    #[tokio::test]
    async fn a_missing_role_mcp_config_fails_the_spawn() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".caucus")).unwrap();
        std::fs::write(
            tmp.path().join(".caucus").join("roles.toml"),
            "[roles.gated]\n\
             system_prompt_template = \"roles/worker.md\"\n\
             mcp_config = \"gate/absent.json\"\n",
        )
        .unwrap();
        let mut mux = mux(&tmp);
        let err = mux.spawn_panel("gated", None, None, None).unwrap_err();
        let expected = tmp.path().join("gate/absent.json");
        assert!(
            format!("{err:#}").contains(&format!("{} not found", expected.display())),
            "{err:#}"
        );
        assert!(mux.panels().is_empty());
    }

    /// A role from a `--roles-file` names its MCP config beside that file,
    /// not in the repo, and the session record keeps the file for a resume.
    #[tokio::test]
    async fn a_roles_file_role_resolves_its_mcp_config_beside_the_file() {
        let tmp = TempDir::new().unwrap();
        let file = crate::config::tests::write_roles_file(tmp.path());
        let session = crate::session::Session::new("test", tmp.path().to_path_buf());
        let config = crate::config::Config::load_with_roles_file(tmp.path(), Some(&file)).unwrap();
        let (mut mux, _signal, _control) =
            super::Multiplexer::new(session, config, area(), 'a', super::LaunchMode::Fresh)
                .unwrap();
        mux.claude = crate::agent::claude_proof::ClaudeProof::proven();
        let err = mux.spawn_panel("bl-main", None, None, None).unwrap_err();
        let expected = tmp.path().join("gate").join("blgate.json");
        assert!(
            format!("{err:#}").contains(&format!("{} not found", expected.display())),
            "{err:#}"
        );
        assert_eq!(mux.build_record().roles_file, Some(file));
    }

    /// A free-form (non-preset) role label resolves to the generic `worker`    /// A free-form (non-preset) role label resolves to the generic `worker`
    /// defaults under that label — so the main worker can name a role caucus
    /// has never heard of and pair it with an inline prompt.
    #[tokio::test]
    async fn generic_role_spec_uses_worker_defaults_under_the_caller_label() {
        let tmp = TempDir::new().unwrap();
        let mux = mux(&tmp);
        let worker = mux.config.roles.get("worker").unwrap().clone();

        let spec = mux.generic_role_spec("perf-profiler");
        assert_eq!(spec.name, "perf-profiler", "keeps the caller's label");
        assert_eq!(
            spec.allowed_tools, worker.allowed_tools,
            "inherits the worker tool allowlist"
        );
        assert_eq!(
            spec.permission_mode, worker.permission_mode,
            "inherits the worker permission mode"
        );
        assert!(
            !spec.allows_task(),
            "a free-form role must not grant the Task tool (Invariant I-7)"
        );
    }

    /// `spawn_role(worktree=true)` accepts free-form role labels: the visible
    /// role keeps its original text, while the git branch/path use a safe slug
    /// and a per-role counter so repeated worktree spawns do not collide.
    #[tokio::test]
    async fn create_role_worktree_sanitizes_labels_and_uses_unique_branches() {
        let tmp = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(tmp.path())
                .args(args)
                .output()
                .expect("run git");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "caucus-test"]);
        git(&["commit", "--allow-empty", "-q", "-m", "init"]);

        let mut mux = mux(&tmp);
        let role = "Perf Profiler: QA/2";
        let first = mux.create_role_worktree(role).unwrap();
        mux.role_counts.insert(role.to_string(), 1);
        let second = mux.create_role_worktree(role).unwrap();

        assert!(first.path.to_string_lossy().contains("perf-profiler-qa-2-"));
        assert!(
            second
                .path
                .to_string_lossy()
                .contains("perf-profiler-qa-2-")
        );
        assert!(first.path.to_string_lossy().ends_with("-1"));
        assert!(second.path.to_string_lossy().ends_with("-2"));
        assert!(first.branch.contains("/perf-profiler-qa-2-"));
        assert!(second.branch.contains("/perf-profiler-qa-2-"));
        assert!(first.branch.ends_with("-1"));
        assert!(second.branch.ends_with("-2"));
        assert_ne!(first.branch, second.branch);

        let summary =
            crate::worktree::cleanup::run_blocking(&crate::worktree::cleanup::CleanupJob {
                repo_root: tmp.path().to_path_buf(),
                worktree_paths: vec![first.path, second.path],
                branches_to_delete: vec![first.branch, second.branch],
                owners: Vec::new(),
                done: None,
            });
        assert!(summary.failed_worktrees.is_empty(), "{summary:?}");
        assert!(summary.failed_branches.is_empty(), "{summary:?}");
    }

    /// On resume, recounting the roster only counts surviving panels, so the
    /// per-role counter under-counts after a mid-session kill — the next branch
    /// index would reuse a surviving branch. `seed_role_counts_floor` raises the
    /// counter to the persisted high-water mark so the next index continues past
    /// every index ever used. The floor is a `max` and never lowers a counter.
    #[tokio::test]
    async fn resume_floor_continues_branch_index_past_killed_panels() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let role = "reviewer";

        // Post-recount counter on resume: two surviving panels (reviewer-1,
        // reviewer-3 — reviewer-2 was killed), so the bare recount is 2 even
        // though a reviewer-3 branch still exists.
        // The branch is `caucus/<suffix>/<role-slug>-<hash>-<index>`; assert on
        // the trailing `-<index>` the per-role counter drives.
        mux.role_counts.insert(role.to_string(), 2);
        let before = mux.role_worktree_request(role);
        assert!(
            before.branch.as_deref().unwrap().ends_with("-3"),
            "without the floor the next index reuses the surviving reviewer-3 branch: {:?}",
            before.branch
        );

        // The persisted high-water mark (reviewer-3 was spawned, then killed).
        mux.seed_role_counts_floor(&HashMap::from([(role.to_string(), 3)]));
        assert_eq!(mux.role_counts.get(role), Some(&3));
        let after = mux.role_worktree_request(role);
        assert!(
            after.branch.as_deref().unwrap().ends_with("-4"),
            "the floor advances the next index past every index ever used: {:?}",
            after.branch
        );

        // A lower floor never lowers a live counter (it is a max).
        mux.seed_role_counts_floor(&HashMap::from([(role.to_string(), 1)]));
        assert_eq!(
            mux.role_counts.get(role),
            Some(&3),
            "the floor is a max, never lowers a live counter"
        );

        mux.shutdown();
    }

    /// The main worker panel cannot be restarted — it is the caller and the
    /// round-delivery target, so tearing it down mid-call would orphan the
    /// request. The guard fires before any teardown (no live panel needed).
    #[tokio::test]
    async fn restart_panel_refuses_the_main_worker() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = PanelId::new();
        mux.main_panel_id = Some(main);

        let err = mux.restart_panel(main).unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot restart the main worker panel"),
            "got: {err}"
        );
    }

    /// A panel spawned onto a worktree opens its timeline with the worktree it
    /// owns — persisted at the manifest's first write, so the directory the
    /// agent worked in is recoverable from its record alone. A panel with no
    /// worktree records no such event. Spawning needs a real agent CLI; the test
    /// is skipped when none is on PATH.
    #[tokio::test]
    async fn spawn_records_the_worktree_a_panel_owns() {
        use crate::agent::lane_event::LaneEventKind;
        use crate::agent::manifest;

        // A temp git repo so `git worktree add` succeeds.
        let tmp = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(tmp.path())
                .args(args)
                .output()
                .expect("run git");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "caucus-test"]);
        git(&["commit", "--allow-empty", "-q", "-m", "init"]);

        let mut mux = mux(&tmp);

        let handle = mux.create_role_worktree("reviewer").unwrap();
        let wt = handle.path.clone();
        let Ok(id) = mux.spawn_panel("reviewer", None, None, Some(wt.clone())) else {
            eprintln!("skipping: no agent CLI on PATH");
            return;
        };
        let agent_id = mux.manifests[&id].agent_id;
        let on_disk = manifest::read(&mux.session.root_dir, agent_id).unwrap();
        assert!(
            on_disk.lane_events().iter().any(|e| matches!(
                &e.kind,
                LaneEventKind::WorktreeCreated { path } if *path == wt
            )),
            "the worktree the panel owns is on its persisted timeline: {:?}",
            on_disk.lane_events()
        );

        // A panel with no worktree records no WorktreeCreated.
        let plain = mux.spawn_panel("reviewer", None, None, None).unwrap();
        let plain_agent = mux.manifests[&plain].agent_id;
        let plain_disk = manifest::read(&mux.session.root_dir, plain_agent).unwrap();
        assert!(
            !plain_disk
                .lane_events()
                .iter()
                .any(|e| matches!(e.kind, LaneEventKind::WorktreeCreated { .. })),
            "a panel with no worktree has nothing to record"
        );

        mux.shutdown();
    }

    /// Restarting a sub-agent panel replaces it with a fresh PTY (a new id) in
    /// the same registry slot — not a duplicate — and keeps its role. Spawning
    /// needs a real agent CLI; the test is skipped when none is on PATH.
    #[tokio::test]
    async fn restart_panel_replaces_the_panel_with_a_fresh_id() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);

        let Ok(old) = mux.spawn_panel("reviewer", None, None, None) else {
            eprintln!("skipping: no agent CLI on PATH");
            return;
        };
        assert_eq!(mux.panels().len(), 1);

        let new = mux.restart_panel(old).unwrap();
        assert_ne!(new, old, "a restart is a fresh PTY → a fresh id");
        assert_eq!(
            mux.panels().len(),
            1,
            "the panel is replaced in place, not duplicated"
        );
        assert!(mux.panels().iter().any(|p| p.id == new));
        assert!(!mux.panels().iter().any(|p| p.id == old));
        assert_eq!(
            mux.panels().iter().find(|p| p.id == new).unwrap().role,
            "reviewer",
            "the role is preserved across the restart"
        );

        mux.shutdown();
    }

    /// A restart on the event loop waits for the claude version probe before
    /// it tears the old panel down: one the probe refuses leaves the old
    /// panel running. Once the probe passes, the replacement launches, is
    /// read off the loop, and lands in its place. Skipped with no claude on
    /// PATH.
    #[tokio::test]
    async fn a_deferred_restart_tears_down_only_once_its_claude_may_start() {
        use crate::agent::claude_proof::ClaudeProof;
        use tokio::sync::oneshot;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let Ok(old) = mux.spawn_panel("reviewer", None, None, None) else {
            eprintln!("skipping: no claude on PATH");
            return;
        };
        let restart = |mux: &mut crate::session::Multiplexer| {
            let (tx, mut rx) = oneshot::channel();
            mux.begin_restart_panel(old, tx);
            for _ in 0..500 {
                mux.poll_pending_spawns();
                if let Ok(reply) = rx.try_recv() {
                    return reply;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("the restart was never answered");
        };

        old_claude(&mut mux, &tmp);
        let refused = restart(&mut mux);
        assert!(
            matches!(&refused, ControlResponse::Error { message }
                if message.contains("update claude to ≥2.1.246")),
            "{refused:?}"
        );
        assert!(mux.panels().iter().any(|p| p.id == old), "torn down");

        mux.claude = ClaudeProof::proven();
        let ControlResponse::Spawned { panel: new } = restart(&mut mux) else {
            panic!("the restart did not land");
        };
        assert_ne!(new, old);
        assert_eq!(mux.panels().len(), 1);
        assert!(mux.panels().iter().any(|p| p.id == new));
        mux.shutdown();
    }

    /// A restart that fails *after* the old panel is torn down must not orphan
    /// the worktree. The old code reused the worktree only on the success path,
    /// so a failed replacement spawn left a checked-out directory no live panel
    /// or resume record referenced. The fix retires it (same disposition as a
    /// kill). The deterministic failure is a known role whose
    /// `system_prompt_template` points at a missing file, so `resolve` fails in
    /// `spawn_panel_inner` after `detach_panel` already ran.
    #[tokio::test]
    async fn restart_panel_failure_retires_the_worktree_not_orphans_it() {
        use crate::agent::manifest::AgentManifest;
        use crate::panel::lifecycle::{Panel, PanelState};
        use crate::pty::{Pty, PtyCommand};
        use crate::role::spec::AgentCli;
        use crate::session::id::AgentId;
        use crate::term::{Grid, OutputCapture};
        use std::time::Duration;

        let tmp = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(tmp.path())
                .args(args)
                .output()
                .expect("run git");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "caucus-test"]);
        git(&["commit", "--allow-empty", "-q", "-m", "init"]);

        // A role whose template cannot resolve, so the resumed spawn fails after
        // teardown — the exact orphan path.
        std::fs::create_dir_all(tmp.path().join(".caucus")).unwrap();
        std::fs::write(
            tmp.path().join(".caucus").join("roles.toml"),
            "[roles.bad-template]\n\
             description = \"missing template\"\n\
             allowed_tools = [\"Read\"]\n\
             permission_mode = \"default\"\n\
             system_prompt_template = \"roles/intentionally-missing.md\"\n",
        )
        .unwrap();

        let mut mux = mux(&tmp);

        // A real worktree the injected panel occupies, so the cleanup job can
        // actually remove it and the test can observe the retirement.
        let handle = mux.create_role_worktree("bad-template").unwrap();
        let wt = handle.path.clone();
        assert!(wt.is_dir(), "worktree created");

        // Inject the panel + its manifest (restart reads the manifest for the
        // role/identity to resume) + its tracked branch.
        let id = PanelId::new();
        let inner = area().inner();
        let pty = Pty::spawn(&PtyCommand::new("/bin/cat"), inner.width, inner.height).unwrap();
        mux.panels.push(Panel {
            id,
            role: "bad-template".to_string(),
            agent_id: AgentId::new(),
            state: PanelState::Idle,
            worktree_path: Some(wt.clone()),
            pty,
            grid: Grid::new(inner.width as usize, inner.height as usize),
            capture: OutputCapture::new(),
        });
        mux.rebuild_layout_tree();
        let mf = AgentManifest::new(
            mux.session.id,
            id,
            "bad-template",
            "bad-template-1",
            AgentCli::Claude,
            None,
        );
        mux.manifests.insert(id, mf);
        mux.worktree_branches.insert(id, handle.branch.clone());

        let err = mux.restart_panel(id).unwrap_err();
        assert!(
            err.to_string().contains("intentionally-missing.md"),
            "the spawn must fail on the unresolvable template: {err}"
        );
        assert!(
            !mux.panels().iter().any(|p| p.id == id),
            "the old panel is detached even though its replacement never launched"
        );

        // Cleanup is a serial async queue — poll for the worktree's removal.
        let mut cleaned = false;
        for _ in 0..100 {
            if !wt.exists() {
                cleaned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            cleaned,
            "a failed restart must retire the worktree, not orphan it"
        );

        mux.shutdown();
    }
}
