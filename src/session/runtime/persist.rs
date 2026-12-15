use super::spawn::Orphan;
use super::*;
use crate::panel::lifecycle;
use crate::role::spec::AgentCli;
use tracing::warn;

impl Multiplexer {
    /// Build a [`SessionRecord`](crate::session::record::SessionRecord) from the live panels + manifests.
    pub(super) fn build_record(&self) -> crate::session::record::SessionRecord {
        use crate::session::record::{PanelRecord, SessionRecord};
        let mut panels: Vec<PanelRecord> = self
            .panels
            .iter()
            .enumerate()
            .map(|(idx, panel)| self.record_of(idx, panel))
            .collect();
        // Sub-host panels not back yet keep their places for the next resume.
        let waiting = self.hosts.restores.iter().map(|restore| &restore.record);
        for record in waiting.chain(&self.hosts.unrestored) {
            panels.push(PanelRecord {
                order_index: panels.len(),
                ..record.clone()
            });
        }
        SessionRecord {
            id: self.session.id,
            topic: self.session.topic.clone(),
            repo_path: self.session.repo_path.clone(),
            created_at: self.session.created_at,
            layout_mode: self.layout_mode,
            panels,
            role_counts: self.role_counts.clone(),
            roles_file: self.config.roles_file.clone(),
            control_sock: self.session.control_sock.clone(),
        }
    }

    /// The record of the live `panel` at `idx` in the roster.
    fn record_of(&self, idx: usize, panel: &Panel) -> crate::session::record::PanelRecord {
        let manifest = self.manifests.get(&panel.id);
        crate::session::record::PanelRecord {
            role: panel.role.clone(),
            agent_cli: manifest.map(|m| m.agent_cli).unwrap_or(AgentCli::Claude),
            model: manifest.and_then(|m| m.model.clone()),
            order_index: idx,
            is_main: self.main_panel_id == Some(panel.id),
            worktree_branch: self.worktree_branches.get(&panel.id).cloned(),
            claude_session_id: manifest.and_then(|m| m.resumable_session_id().map(str::to_string)),
            host: panel.pty.host().map(str::to_string),
            agent_id: Some(panel.agent_id),
            panel_id: Some(panel.id),
            attribution: self.attribution.get(&panel.id).copied().unwrap_or_default(),
        }
    }

    /// `panel` carries on the lane `record` names, resumed or re-adopted: the
    /// tasks that lane held follow it, and its attribution starts where the
    /// lane's was decided. Only a lane never decided starts at `Unknown`.
    pub(crate) fn take_up_lane(
        &mut self,
        record: &crate::session::record::PanelRecord,
        panel: PanelId,
        resumed: bool,
    ) {
        self.rebind_tasks(record.panel_id, panel, resumed);
        if record.attribution != crate::session::record::Attribution::Unknown {
            self.attribution.insert(panel, record.attribution);
        }
    }

    /// The record `panel` has in the session record, if it is live.
    pub(super) fn panel_record(
        &self,
        panel: PanelId,
    ) -> Option<crate::session::record::PanelRecord> {
        let idx = self.panels.iter().position(|p| p.id == panel)?;
        Some(self.record_of(idx, &self.panels[idx]))
    }

    /// Persist the session roster to `<session_root>/session.json`. Called
    /// after every roster change so a relaunch can resume from the latest
    /// state. A write failure is logged, not fatal — a stale record is better
    /// than aborting the session.
    pub fn persist_record(&mut self) {
        let record = self.build_record();
        match record.write(&self.session.root_dir) {
            // The record names every panel's current id: tasks moved to one
            // no longer need moving back after a crash.
            Ok(()) => self.tasks.confirm_rebinds(),
            Err(err) => warn!(error = %err, "session record write failed"),
        }
    }

    /// Kill every panel and close the session — used on shutdown so no agent
    /// process is orphaned.
    ///
    /// The `Active -> Closed` transition goes through `session::state::transition`
    /// (Invariant I-1, the single owner of session state).
    pub fn shutdown(&mut self) {
        // Tear down any in-flight deferred worktree spawns first: block for each
        // worker thread's `git worktree add`, remove the orphan it created (the
        // panel will never launch), and answer the blocked MCP call. Done before
        // `persist_record` so the record reflects no half-spawned panels.
        self.abort_pending_spawns();
        self.abort_host_spawns();
        self.abort_pending_waits();
        self.abort_pending_sends();

        // Persist the final roster before tearing panels down — this is the
        // record `caucus resume` reads. Worktree directories are removed
        // below, but their branches persist, so the record stays resumable.
        self.persist_record();
        self.abort_host_restores();

        // Kill every panel's PTY and collect its worktree. `kill_panel` is
        // avoided here: it enqueues worktree cleanup onto the async queue,
        // whose consumer task is aborted with the tokio runtime the instant
        // the event loop returns — so the worktrees would never be removed.
        // Each worktree is credited to the agent that occupied it, so a panel's
        // timeline records the removal even though the whole session is going
        // away — the manifests outlive the process and are what a later reader
        // has. Branches are kept — they hold the sub-agents' commits and
        // merging is the user's call (`docs/design.md` §5).
        // Every agent is hung up before any is waited on, so their exits run
        // side by side instead of one grace after another.
        for panel in &mut self.panels {
            panel.pty.hang_up();
        }
        let mut orphans = Vec::new();
        for panel in &mut self.panels {
            if let Err(err) = lifecycle::kill(panel) {
                warn!(panel = %panel.id, error = %err, "panel kill on shutdown failed");
            }
            if let Some(path) = panel.worktree_path.clone() {
                orphans.push(Orphan {
                    host: panel.pty.host().map(str::to_string),
                    path,
                    branch: self.worktree_branches.get(&panel.id).cloned(),
                    owner: Some(panel.agent_id),
                    unrecorded_turns: self.hosts.take_unrecorded_turns(panel.id),
                });
            }
        }
        self.panels.clear();
        self.manifests.clear();

        // Local worktrees are removed before this returns, sub-host ones by
        // host tasks that `close_hosts` waits for — both before the runtime
        // goes away.
        self.dispose_worktrees(orphans, true);

        if self.session.state() == crate::session::state::SessionState::Active {
            let _ = crate::session::state::transition(
                &mut self.session,
                crate::session::state::SessionState::Closed,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::mcp::protocol::{ControlRequest, ControlResponse, Placement};
    use crate::panel::lifecycle::{Panel, PanelState};
    use crate::pty::{Pty, PtyCommand};
    use crate::render::LayoutMode;
    use crate::session::id::AgentId;
    use crate::session::runtime::test_support::*;
    use crate::term::{Grid, OutputCapture};
    use tempfile::TempDir;

    fn push_cat_panel(mux: &mut super::Multiplexer, role: &str) -> crate::session::PanelId {
        push_panel(mux, role, &PtyCommand::new("/bin/cat"))
    }

    fn push_panel(
        mux: &mut super::Multiplexer,
        role: &str,
        cmd: &PtyCommand,
    ) -> crate::session::PanelId {
        let id = crate::session::PanelId::new();
        let inner = area().inner();
        let pty = Pty::spawn(cmd, inner.width, inner.height).unwrap();
        mux.panels.push(Panel {
            id,
            role: role.to_string(),
            agent_id: AgentId::new(),
            state: PanelState::Idle,
            worktree_path: None,
            pty,
            grid: Grid::new(inner.width as usize, inner.height as usize),
            capture: OutputCapture::new(),
        });
        mux.rebuild_layout_tree();
        id
    }

    /// The multiplexer writes `session.json` on `shutdown`, and the record
    /// round-trips back through `SessionRecord::read`.
    #[tokio::test]
    async fn shutdown_persists_a_session_record() {
        use crate::session::record::SessionRecord;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let root = mux.session.root_dir.clone();
        let id = mux.session.id;

        mux.shutdown();

        let record = SessionRecord::read(&root).expect("session.json written on shutdown");
        assert_eq!(record.id, id);
        assert_eq!(record.layout_mode, LayoutMode::Tiled);
        assert!(record.panels.is_empty(), "no panels were spawned");
    }

    /// Two agents that each take 1 s to exit on `SIGHUP` both finish, and
    /// their exits overlap instead of running one after the other.
    #[tokio::test]
    async fn shutdown_waits_for_every_agent_to_exit_side_by_side() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let markers = [tmp.path().join("a"), tmp.path().join("b")];
        for marker in &markers {
            let mut cmd = PtyCommand::new("/bin/sh");
            cmd.args = vec![
                "-c".into(),
                "trap ': > \"$0.start\"; sleep 1; : > \"$0\"; exit 0' HUP; \
                 : > \"$0.ready\"; while :; do sleep 0.05; done"
                    .into(),
                marker.clone().into(),
            ];
            push_panel(&mut mux, "worker", &cmd);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !markers.iter().all(|m| m.with_extension("ready").exists()) {
            assert!(std::time::Instant::now() < deadline, "a trap never set");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        mux.shutdown();

        let mtime = |path: std::path::PathBuf| {
            std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or_else(|e| panic!("{} was killed mid-exit: {e}", path.display()))
        };
        let [(a_start, a_end), (b_start, b_end)] =
            markers.map(|m| (mtime(m.with_extension("start")), mtime(m)));
        assert!(
            a_start < b_end && b_start < a_end,
            "the exits ran one after the other"
        );
    }

    /// The main worker identity is persisted independently from panel order:
    /// moving the main panel later must not make panel 0 become main on resume.
    #[tokio::test]
    async fn build_record_marks_main_independent_of_order_index() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let other = push_cat_panel(&mut mux, "worker");
        let main = push_cat_panel(&mut mux, "main");
        mux.main_panel_id = Some(main);

        let record = mux.build_record();
        assert_eq!(record.panels[0].order_index, 0);
        assert_eq!(record.panels[0].role, "worker");
        assert_ne!(other, main);
        assert!(
            !record.panels[0].is_main,
            "panel 0 must not become main just because it is first"
        );
        assert!(
            record.panels[1].is_main,
            "the main marker must follow main_panel_id, not order_index"
        );

        mux.shutdown();
    }

    /// `build_record` carries the per-role spawn high-water mark so resume can
    /// restore it as a floor and not reuse a branch index after a kill.
    #[tokio::test]
    async fn build_record_persists_role_counts() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.role_counts.insert("reviewer".to_string(), 3);

        let record = mux.build_record();
        assert_eq!(
            record.role_counts.get("reviewer"),
            Some(&3),
            "the spawn high-water mark must persist into the record"
        );

        mux.shutdown();
    }

    /// `shutdown` must remove worktrees synchronously — the async cleanup
    /// queue is aborted with the tokio runtime the instant the event loop
    /// returns, so an enqueued cleanup would never run and the worktree would
    /// leak on every caucus exit.
    #[tokio::test]
    async fn shutdown_cleans_up_worktrees_synchronously() {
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
        let resp = mux.execute_control(ControlRequest::SpawnRole {
            role: "worker".into(),
            placement: Placement {
                host: None,
                worktree: true,
            },
            model: None,
            agent_cli: None,
            prompt: None,
        });
        let panel_id = match resp {
            ControlResponse::Spawned { panel } => panel,
            // No `claude` on PATH / spawn failed — cannot exercise shutdown
            // worktree cleanup here; skip rather than fail spuriously.
            _ => {
                mux.shutdown();
                return;
            }
        };
        let wt = mux
            .panels()
            .iter()
            .find(|p| p.id == panel_id)
            .and_then(|p| p.worktree_path.clone())
            .expect("worktree panel has a worktree path");
        assert!(wt.is_dir(), "worktree directory created");

        mux.shutdown();
        assert!(
            !wt.exists(),
            "shutdown must remove the worktree, not leak it"
        );
    }
}
