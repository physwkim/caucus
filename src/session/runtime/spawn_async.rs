//! Off-event-loop spawns for `spawn_role` and `restart_panel`.
//!
//! `git worktree add` is a subprocess that can take hundreds of milliseconds on
//! a large repo or a slow disk, and a claude launched here waits for the
//! `claude --version` probe and is read once it runs
//! ([`crate::agent::claude_proof`]). Running any of these inline in
//! [`Multiplexer::drain_control`] froze the single-threaded event loop for that
//! whole time — no input, no PTY pumping, no redraw. So the live control-socket
//! path defers them: the cheap request-building stays on the event loop, the
//! slow parts run on worker threads, and the MCP tool call's reply is sent
//! *later* — from [`Multiplexer::poll_pending_spawns`], once the panel has
//! landed or been refused. Besides `wait` (`session::runtime::wait`), this is the one
//! deferred-reply path in the control protocol (`docs/design.md` §0 #4);
//! every other request still answers synchronously.
//!
//! A worktree on a sub-host is made by a task instead of a thread: this
//! repo's `HEAD` is pushed to the host's checkout as the lane's branch, then
//! the host's daemon checks the branch out as the worktree.

use super::hosts::{HostRepo, within};
use super::spawn::{Launched, Orphan, RestartPlan, Restarted, SpawnPanelOpts};
use super::*;
use crate::mcp::McpError;
use crate::mcp::protocol::{ControlResponse, Placement};
use crate::role::spec::AgentCli;
use crate::session::id::PanelId;
use crate::worktree::manager::{WorktreeHandle, WorktreeRequest, create as create_worktree};
use crate::worktree::remote::push_head;
use tokio::sync::oneshot;
use tracing::warn;

/// Where [`Multiplexer::finish_spawn_role`] launches a panel.
pub(crate) struct Site {
    /// The sub-host; `None` is this machine.
    pub(crate) host: Option<String>,
    /// The worktree already made for it on that machine.
    pub(crate) worktree: Option<WorktreeHandle>,
}

/// How a pending spawn's worktree is being made.
enum Making {
    /// `git worktree add` on a worker thread here.
    Here(std::sync::mpsc::Receiver<Result<WorktreeHandle, String>>),
    /// The push and the daemon's checkout, in a task against the host. The
    /// task removes a worktree whose receiver is gone.
    Host(oneshot::Receiver<Result<WorktreeHandle, String>>),
}

/// A `spawn_role` or `restart_panel` whose slow parts run off the event loop.
/// Once it lands or is refused, `reply` answers the deferred MCP tool call.
pub(crate) struct PendingSpawn {
    /// The role label — also counted by [`Multiplexer::role_worktree_request`]
    /// so a second concurrent same-role spawn gets a distinct sequence number.
    pub(crate) role: String,
    stage: Stage,
    /// The control-socket oneshot the MCP call is blocked on.
    reply: oneshot::Sender<ControlResponse>,
}

enum Stage {
    /// Its worktree is being made; `opts` launch the panel in it.
    Making {
        making: Making,
        opts: SpawnPanelOpts,
    },
    /// Waiting for the claude version probe, when it launches a claude here.
    Version(Job),
    /// Launched; the claude it started here is being read.
    Read {
        launched: Box<Launched>,
        landing: Landing,
        read: std::sync::mpsc::Receiver<Result<(), String>>,
    },
}

enum Job {
    /// A new panel, in `worktree` if one was made for it.
    Role {
        opts: SpawnPanelOpts,
        worktree: Option<WorktreeHandle>,
    },
    Restart(RestartPlan),
}

impl Job {
    fn opts(&self) -> &SpawnPanelOpts {
        match self {
            Job::Role { opts, .. } => opts,
            Job::Restart(plan) => &plan.opts,
        }
    }

    fn tool(&self) -> &'static str {
        match self {
            Job::Role { .. } => "spawn_role",
            Job::Restart(_) => "restart_panel",
        }
    }
}

/// What becomes of a launched panel when it lands or is refused.
enum Landing {
    Role {
        host: Option<String>,
        worktree: Option<WorktreeHandle>,
    },
    Restart(Restarted),
}

/// One move of a pending spawn.
enum Step {
    Wait(Stage),
    /// Moved on; try the next stage now.
    Next(Stage),
    Done(ControlResponse),
}

impl Multiplexer {
    /// Launch a panel for `role` once its worktree (if any) is ready, sharing
    /// the leak-guard with the synchronous path: a spawn that fails *after* the
    /// worktree was created enqueues the dir+branch for cleanup so it is never
    /// orphaned (the branch is empty — the sub-agent never ran — so it is
    /// deleted, Invariant I-3). The single place this finish logic lives.
    pub(crate) fn finish_spawn_role(
        &mut self,
        role: &str,
        model: Option<&str>,
        agent_cli: Option<AgentCli>,
        prompt: Option<&str>,
        site: Site,
    ) -> Result<PanelId, McpError> {
        let Site {
            host,
            worktree: wt_handle,
        } = site;
        let worktree_path = wt_handle.as_ref().map(|h| h.path.clone());
        let worktree_branch = wt_handle.as_ref().map(|h| h.branch.clone());
        // `spawn_panel_resume` with no resume id is a plain spawn that also
        // records the worktree branch (so `caucus resume` can re-attach it). The
        // inline `prompt`, when set, becomes the role's system prompt — the
        // free-form-role path (`docs/design.md` §6).
        let spawned = self.spawn_panel_resume(
            role,
            agent_cli,
            model.map(str::to_string),
            worktree_path,
            worktree_branch,
            None,
            prompt.map(str::to_string),
            host.clone(),
        );
        match spawned {
            Ok(id) => {
                self.persist_record();
                Ok(id)
            }
            Err(e) => {
                if let Some(h) = wt_handle {
                    self.dispose_worktrees(vec![Orphan::unworked(host, h)], false);
                }
                Err(McpError::Tool(format!("spawn_role: {e:#}")))
            }
        }
    }

    /// Begin a deferred `spawn_role` on `host` (`None`: this machine): a
    /// worktree, when asked for, is made off the event loop, and a claude
    /// launched here waits for the version probe and is read off it. The
    /// `reply` is *not* answered here — it is moved into the pending entry
    /// and sent once [`Multiplexer::poll_pending_spawns`] lands the panel or
    /// refuses it. A role or host refused now is refused at once.
    pub(crate) fn begin_spawn_role(
        &mut self,
        role: String,
        Placement { host, worktree }: Placement,
        model: Option<String>,
        agent_cli: Option<AgentCli>,
        prompt: Option<String>,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        if let Err(e) = self.admit_role(&role, agent_cli, model.as_deref(), prompt.is_some()) {
            let _ = reply.send(ControlResponse::error(format!("spawn_role: {e}")));
            return;
        }
        let opts = SpawnPanelOpts {
            role: role.clone(),
            agent_cli,
            model,
            worktree_path: None,
            worktree_branch: None,
            resume_session_id: None,
            // The inline `prompt`, when set, becomes the role's system prompt
            // — the free-form-role path (`docs/design.md` §6).
            inline_prompt: prompt,
            caucus_mcp: None,
            host,
        };
        if self.claude_here(&opts) {
            self.claude.version.ask();
        }
        let stage = if worktree {
            let req = self.role_worktree_request(&role);
            let making = match opts.host.clone() {
                None => {
                    let (tx, rx) = std::sync::mpsc::channel();
                    // The worker thread owns only the request; it touches no
                    // `Multiplexer` state, so nothing `!Send` crosses the
                    // boundary.
                    std::thread::spawn(move || {
                        let result =
                            create_worktree(&req).map_err(|e| format!("worktree create: {e}"));
                        // The receiver lives in the event loop's
                        // `pending_spawns`; a send failure just means the
                        // multiplexer is gone — nothing to do.
                        let _ = tx.send(result);
                    });
                    Making::Here(rx)
                }
                Some(host) => match self.remote_target(&host) {
                    Ok(target) => Making::Host(self.make_host_worktree(&host, target.repo, req)),
                    Err(err) => {
                        let _ = reply.send(ControlResponse::error(format!("spawn_role: {err:#}")));
                        return;
                    }
                },
            };
            Stage::Making { making, opts }
        } else {
            Stage::Version(Job::Role {
                opts,
                worktree: None,
            })
        };
        self.pending_spawns
            .push(PendingSpawn { role, stage, reply });
    }

    /// Begin a deferred `restart_panel`: refused now if the panel cannot be
    /// restarted, else its replacement launches once a claude it starts here
    /// may, and the old panel goes only then.
    pub(crate) fn begin_restart_panel(
        &mut self,
        panel: PanelId,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        if !self.panels.iter().any(|p| p.id == panel) {
            let _ = reply.send(ControlResponse::error(McpError::NoSuchPanel(panel)));
            return;
        }
        match self.restart_plan(panel) {
            Ok(plan) => {
                if self.claude_here(&plan.opts) {
                    self.claude.version.ask();
                }
                self.pending_spawns.push(PendingSpawn {
                    role: plan.opts.role.clone(),
                    stage: Stage::Version(Job::Restart(plan)),
                    reply,
                });
            }
            Err(e) => {
                let _ = reply.send(ControlResponse::error(format!("restart_panel: {e:#}")));
            }
        }
    }

    /// Push this repo's `HEAD` to `repo` as `req`'s branch and have the host
    /// check it out at `req`'s path in its checkout. The answer comes on the
    /// returned receiver; a worktree it can no longer be delivered on, or
    /// whose making failed part way, is removed with its branch: neither ever
    /// held an agent's work.
    pub(super) fn make_host_worktree(
        &mut self,
        host: &str,
        repo: HostRepo,
        req: WorktreeRequest,
    ) -> oneshot::Receiver<Result<WorktreeHandle, String>> {
        let HostRepo { link, dir, url } = repo;
        let branch = req.default_branch();
        let path = WorktreeRequest {
            repo_root: dir.clone(),
            ..req
        }
        .default_path();
        let here = self.session.repo_path.clone();
        let host = host.to_string();
        let (tx, rx) = oneshot::channel();
        self.spawn_host_task(async move {
            let made = within(async {
                push_head(&here, &url, &branch).await?;
                link.add_worktree(&dir, &path, &branch).await
            })
            .await;
            let unclaimed = match made {
                Ok(resolved) => tx
                    .send(Ok(WorktreeHandle {
                        path: resolved,
                        branch: branch.clone(),
                        repo_root: dir.clone(),
                    }))
                    .is_err(),
                Err(err) => {
                    let _ = tx.send(Err(format!("worktree on host {host}: {err}")));
                    true
                }
            };
            if unclaimed
                && let Err(err) = within(link.remove_worktree(&dir, &path, Some(&branch))).await
            {
                warn!(%host, path = %path.display(), %branch, error = %err, "unclaimed sub-host worktree not removed");
            }
        });
        rx
    }

    /// Move every deferred spawn as far as it can go without waiting, and
    /// answer each that landed or was refused. Called once per event-loop
    /// tick.
    pub(crate) fn poll_pending_spawns(&mut self) {
        for pending in std::mem::take(&mut self.pending_spawns) {
            let PendingSpawn {
                role,
                mut stage,
                reply,
            } = pending;
            loop {
                match self.step(&role, stage) {
                    Step::Next(next) => stage = next,
                    Step::Wait(stage) => {
                        self.pending_spawns
                            .push(PendingSpawn { role, stage, reply });
                        break;
                    }
                    Step::Done(response) => {
                        // A dropped reply channel means the MCP client
                        // disconnected before we answered — the spawn still
                        // happened, which is fine.
                        let _ = reply.send(response);
                        break;
                    }
                }
            }
        }
    }

    fn step(&mut self, role: &str, stage: Stage) -> Step {
        match stage {
            Stage::Making {
                mut making,
                mut opts,
            } => {
                let made = match &mut making {
                    Making::Here(rx) => match rx.try_recv() {
                        Ok(result) => result,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            return Step::Wait(Stage::Making { making, opts });
                        }
                        // The worker thread vanished without a result (panic).
                        // No worktree was created, so there is nothing to clean
                        // up.
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            Err("worktree creation thread failed".to_string())
                        }
                    },
                    Making::Host(rx) => match rx.try_recv() {
                        Ok(result) => result,
                        Err(oneshot::error::TryRecvError::Empty) => {
                            return Step::Wait(Stage::Making { making, opts });
                        }
                        // The task was dropped before it answered: shutdown is
                        // tearing the host work down, and it made nothing it
                        // kept.
                        Err(oneshot::error::TryRecvError::Closed) => {
                            Err("sub-host worktree task ended without an answer".to_string())
                        }
                    },
                };
                match made {
                    Ok(handle) => {
                        opts.worktree_path = Some(handle.path.clone());
                        opts.worktree_branch = Some(handle.branch.clone());
                        Step::Next(Stage::Version(Job::Role {
                            opts,
                            worktree: Some(handle),
                        }))
                    }
                    Err(msg) => Step::Done(ControlResponse::error(msg)),
                }
            }
            Stage::Version(job) => {
                if self.claude_here(job.opts()) {
                    match self.claude.version.verdict() {
                        None => return Step::Wait(Stage::Version(job)),
                        Some(Err(why)) => {
                            let tool = job.tool();
                            if let Job::Role {
                                opts,
                                worktree: Some(handle),
                            } = job
                            {
                                self.dispose_worktrees(
                                    vec![Orphan::unworked(opts.host, handle)],
                                    false,
                                );
                            }
                            return Step::Done(ControlResponse::error(format!(
                                "{tool}: cannot start claude for role '{role}': {why}"
                            )));
                        }
                        Some(Ok(())) => {}
                    }
                }
                let tool = job.tool();
                let launched = match job {
                    Job::Role { opts, worktree } => {
                        let host = opts.host.clone();
                        match self.launch(opts) {
                            Ok(launched) => Ok((launched, Landing::Role { host, worktree })),
                            Err(e) => {
                                if let Some(handle) = worktree {
                                    self.dispose_worktrees(
                                        vec![Orphan::unworked(host, handle)],
                                        false,
                                    );
                                }
                                Err(e)
                            }
                        }
                    }
                    Job::Restart(plan) => self
                        .restart_launch(plan)
                        .map(|(launched, restarted)| (launched, Landing::Restart(restarted))),
                };
                match launched {
                    Ok((launched, landing)) => match launched.claude_here() {
                        Some(pid) => Step::Next(Stage::Read {
                            read: self.claude.read_off_loop(pid),
                            launched: Box::new(launched),
                            landing,
                        }),
                        None => Step::Done(self.land_pending(launched, landing)),
                    },
                    Err(e) => Step::Done(ControlResponse::error(format!("{tool}: {e:#}"))),
                }
            }
            Stage::Read {
                launched,
                landing,
                read,
            } => {
                let why = match read.try_recv() {
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        return Step::Wait(Stage::Read {
                            launched,
                            landing,
                            read,
                        });
                    }
                    Ok(Ok(())) => return Step::Done(self.land_pending(*launched, landing)),
                    Ok(Err(why)) => why,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        "the read of its claude ended without an answer".to_owned()
                    }
                };
                let tool = match &landing {
                    Landing::Role { .. } => "spawn_role",
                    Landing::Restart(_) => "restart_panel",
                };
                self.refuse_pending(*launched, landing);
                Step::Done(ControlResponse::error(format!(
                    "{tool}: cannot start claude for role '{role}': {why}"
                )))
            }
        }
    }

    fn land_pending(&mut self, launched: Launched, landing: Landing) -> ControlResponse {
        let panel = match landing {
            Landing::Role { .. } => {
                let panel = self.land(launched);
                self.persist_record();
                panel
            }
            Landing::Restart(restarted) => self.restart_land(launched, restarted),
        };
        ControlResponse::Spawned { panel }
    }

    fn refuse_pending(&mut self, launched: Launched, landing: Landing) {
        match landing {
            Landing::Role { host, worktree } => {
                self.drop_launched(launched);
                if let Some(handle) = worktree {
                    self.dispose_worktrees(vec![Orphan::unworked(host, handle)], false);
                }
            }
            Landing::Restart(restarted) => self.restart_refused(launched, restarted),
        }
    }

    /// Tear down every in-flight deferred spawn on shutdown. Each worker thread
    /// making a worktree is almost done (`git worktree add` is the slow step we
    /// are waiting on), so block briefly for its result; any worktree it
    /// created is removed synchronously here — the panel will never launch, so
    /// the dir+branch must not be left behind (the cleanup queue's consumer is
    /// torn down with the runtime, so deferring is not an option). A sub-host
    /// task is not waited for: closing its receiver makes the task remove what
    /// it makes, and a worktree it already delivered is removed from here. A
    /// launched panel is killed, and a restart's worktree, which no panel
    /// holds any more, is retired. Each blocked MCP call is told the
    /// multiplexer is shutting down.
    pub(crate) fn abort_pending_spawns(&mut self) {
        let mut orphans = Vec::new();
        for pending in std::mem::take(&mut self.pending_spawns) {
            match pending.stage {
                Stage::Making { making, opts } => {
                    let made = match making {
                        // The worker thread sends exactly once then exits; recv
                        // blocks only until `git worktree add` returns.
                        Making::Here(rx) => rx.recv().ok().and_then(Result::ok),
                        Making::Host(mut rx) => {
                            rx.close();
                            rx.try_recv().ok().and_then(Result::ok)
                        }
                    };
                    orphans.extend(made.map(|h| Orphan::unworked(opts.host, h)));
                }
                Stage::Version(Job::Role {
                    opts,
                    worktree: Some(handle),
                }) => orphans.push(Orphan::unworked(opts.host, handle)),
                Stage::Version(_) => {}
                Stage::Read {
                    launched, landing, ..
                } => {
                    self.drop_launched(*launched);
                    match landing {
                        Landing::Role {
                            host,
                            worktree: Some(handle),
                        } => orphans.push(Orphan::unworked(host, handle)),
                        Landing::Role { worktree: None, .. } => {}
                        Landing::Restart(restarted) => orphans.extend(restarted.orphan()),
                    }
                }
            }
            let _ = pending.reply.send(ControlResponse::error(
                "caucus multiplexer is shutting down",
            ));
        }
        self.dispose_worktrees(orphans, true);
    }
}

#[cfg(test)]
mod tests {
    use crate::mcp::protocol::ControlResponse;
    use crate::session::runtime::test_support::*;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::sync::oneshot;

    /// A temp git repo so `git worktree add` succeeds.
    fn init_git_repo(dir: &std::path::Path) {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .output()
                .expect("run git");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "caucus-test"]);
        git(&["commit", "--allow-empty", "-q", "-m", "init"]);
    }

    /// Drive `poll_pending_spawns` until the queue drains or the budget runs
    /// out. Returns whether it drained.
    async fn drain(mux: &mut crate::session::Multiplexer) -> bool {
        for _ in 0..200 {
            mux.poll_pending_spawns();
            if mux.pending_spawns.is_empty() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        mux.pending_spawns.is_empty()
    }

    /// An in-flight deferred spawn reserves its per-role sequence number, so a
    /// second concurrent same-role spawn does not compute the same branch name
    /// and collide on `git worktree add`. This is the concurrency invariant the
    /// async path introduces (the synchronous path could not interleave).
    #[tokio::test]
    async fn deferred_spawn_reserves_the_next_role_count() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);

        let first = mux.role_worktree_request("worker");
        assert!(first.branch.as_ref().unwrap().ends_with("-1"));

        // Register an in-flight spawn (its git add will fail outside a repo, but
        // the pending entry is recorded immediately — we never poll it).
        let (tx, _rx) = oneshot::channel();
        mux.begin_spawn_role("worker".into(), here(true), None, None, None, tx);
        assert_eq!(mux.pending_spawns.len(), 1);

        let second = mux.role_worktree_request("worker");
        assert!(
            second.branch.as_ref().unwrap().ends_with("-2"),
            "the in-flight spawn must reserve -1 so the next is -2: {:?}",
            second.branch
        );
    }

    /// The live socket path refuses a role outside a closed set at once: no
    /// pending spawn, so no `git worktree add`, and the reply is the refusal.
    #[tokio::test]
    async fn closed_role_set_refuses_a_deferred_spawn_before_its_worktree() {
        let tmp = TempDir::new().unwrap();
        write_closed_roles(tmp.path());
        let mut mux = mux(&tmp);

        let (tx, rx) = oneshot::channel();
        mux.begin_spawn_role("worker".into(), here(true), None, None, None, tx);
        assert!(mux.pending_spawns.is_empty(), "no worktree is started");
        match rx.await.expect("a reply is delivered") {
            ControlResponse::Error { message } => {
                assert!(message.contains("not in the closed role set"), "{message}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A deferred spawn whose `git worktree add` fails (outside a repo) drains
    /// and answers the blocked MCP call with an error rather than hanging.
    #[tokio::test]
    async fn deferred_spawn_worktree_failure_replies_error() {
        let tmp = TempDir::new().unwrap(); // not a git repo
        let mut mux = mux(&tmp);

        let (tx, rx) = oneshot::channel();
        mux.begin_spawn_role("reviewer".into(), here(true), None, None, None, tx);
        assert!(
            drain(&mut mux).await,
            "a failed worktree create still drains"
        );

        let resp = rx.await.expect("a reply is delivered");
        assert!(
            matches!(resp, ControlResponse::Error { .. }),
            "git worktree add outside a repo must fail the spawn: {resp:?}"
        );
    }

    /// In a real repo the off-thread `git worktree add` completes and
    /// `poll_pending_spawns` delivers exactly one reply, then drains. (With an
    /// agent CLI on PATH the panel launches → `Spawned`; without one the spawn
    /// fails after the worktree is created → `Error`. Either way the deferral
    /// delivered a reply off the event loop, which is the contract.)
    #[tokio::test]
    async fn deferred_spawn_in_a_repo_delivers_a_reply_and_drains() {
        let tmp = TempDir::new().unwrap();
        init_git_repo(tmp.path());
        let mut mux = mux(&tmp);

        let (tx, rx) = oneshot::channel();
        mux.begin_spawn_role("reviewer".into(), here(true), None, None, None, tx);
        assert_eq!(
            mux.pending_spawns.len(),
            1,
            "the deferred spawn is registered"
        );

        assert!(drain(&mut mux).await, "the deferred spawn must drain");
        let resp = rx.await.expect("a reply is delivered");
        assert!(matches!(
            resp,
            ControlResponse::Spawned { .. } | ControlResponse::Error { .. }
        ));

        mux.shutdown();
    }

    /// `abort_pending_spawns` (run on shutdown) blocks for the worker thread,
    /// removes the orphan worktree it created (the panel will never launch), and
    /// answers the blocked MCP call — no leak, no hang.
    #[tokio::test]
    async fn shutdown_aborts_pending_spawns_and_cleans_their_worktrees() {
        let tmp = TempDir::new().unwrap();
        init_git_repo(tmp.path());
        let mut mux = mux(&tmp);
        let worktrees = tmp.path().join(".caucus").join("worktrees");

        let (tx, rx) = oneshot::channel();
        mux.begin_spawn_role("reviewer".into(), here(true), None, None, None, tx);

        // Tear down without ever polling: abort owns the cleanup.
        mux.abort_pending_spawns();
        assert!(mux.pending_spawns.is_empty());

        let resp = rx.await.expect("a reply is delivered");
        assert!(
            matches!(resp, ControlResponse::Error { .. }),
            "an aborted spawn is answered with a shutdown error: {resp:?}"
        );
        let empty = std::fs::read_dir(&worktrees)
            .map(|mut d| d.next().is_none())
            .unwrap_or(true);
        assert!(empty, "the orphan worktree must be removed synchronously");
    }

    fn here(worktree: bool) -> crate::mcp::protocol::Placement {
        crate::mcp::protocol::Placement {
            host: None,
            worktree,
        }
    }

    const OLD_CLAUDE: &str = "claude 2.1.200 predates 2.1.246, the first to set CLAUDE_PID: \
                              update claude to ≥2.1.246";

    fn reply_of(rx: &mut oneshot::Receiver<ControlResponse>) -> Option<ControlResponse> {
        rx.try_recv().ok()
    }

    /// A claude spawn on the event loop waits for the version probe off it:
    /// the loop's poll returns while the probe runs, and the reply comes
    /// once the probe answers — here, with its refusal.
    #[tokio::test]
    async fn a_claude_spawn_waits_for_its_version_probe_off_the_loop() {
        use crate::agent::claude_proof::ClaudeProof;
        use std::sync::{Arc, Mutex};
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        mux.claude = ClaudeProof::scripted(
            move || {
                let _ = gate.lock().unwrap().recv();
                Err(OLD_CLAUDE.into())
            },
            |_| Ok(()),
        );

        let (tx, mut rx) = oneshot::channel();
        mux.begin_spawn_role("reviewer".into(), here(false), None, None, None, tx);
        let polled = std::time::Instant::now();
        for _ in 0..5 {
            mux.poll_pending_spawns();
        }
        assert!(polled.elapsed() < Duration::from_secs(1), "the poll waited");
        assert!(reply_of(&mut rx).is_none(), "answered before the probe");
        assert_eq!(mux.pending_spawns.len(), 1);

        release.send(()).unwrap();
        assert!(drain(&mut mux).await);
        match reply_of(&mut rx) {
            Some(ControlResponse::Error { message }) => {
                assert!(message.contains("update claude to ≥2.1.246"), "{message}")
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert!(mux.panels.is_empty() && mux.manifests.is_empty());
        mux.shutdown();
    }

    /// A failed version probe is not kept: the next claude spawn probes
    /// again, and launches once that probe passes.
    #[tokio::test]
    async fn a_failed_version_probe_is_probed_again_at_the_next_claude_spawn() {
        use crate::agent::claude_proof::ClaudeProof;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.claude = ClaudeProof::scripted(
            || match CALLS.fetch_add(1, Ordering::SeqCst) {
                0 => Err(OLD_CLAUDE.into()),
                _ => Ok(()),
            },
            |_| Ok(()),
        );
        async fn spawn(mux: &mut crate::session::Multiplexer) -> ControlResponse {
            let (tx, mut rx) = oneshot::channel();
            mux.begin_spawn_role("reviewer".into(), here(false), None, None, None, tx);
            assert!(drain(mux).await);
            reply_of(&mut rx).expect("answered")
        }
        let refused = spawn(&mut mux).await;
        assert!(
            matches!(&refused, ControlResponse::Error { message } if message.contains("update claude")),
            "{refused:?}"
        );
        let next = spawn(&mut mux).await;
        assert_eq!(CALLS.load(Ordering::SeqCst), 2, "probed again");
        assert!(
            !matches!(&next, ControlResponse::Error { message } if message.contains("update claude")),
            "{next:?}"
        );
        mux.shutdown();
    }

    /// A claude that cannot prove its hook signals is refused with the
    /// reason, on every spawn path; none runs in Screen mode instead.
    #[tokio::test]
    async fn a_claude_that_cannot_prove_its_signals_is_refused_not_screened() {
        use crate::agent::claude_proof::ClaudeProof;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.claude = ClaudeProof::scripted(|| Err(OLD_CLAUDE.into()), |_| Ok(()));

        let err = mux
            .spawn_panel("reviewer", None, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("update claude to ≥2.1.246"), "{err}");
        let (tx, mut rx) = oneshot::channel();
        mux.begin_spawn_role("reviewer".into(), here(false), None, None, None, tx);
        assert!(drain(&mut mux).await);
        assert!(
            matches!(reply_of(&mut rx), Some(ControlResponse::Error { message })
                if message.contains("update claude to ≥2.1.246"))
        );
        assert!(mux.panels.is_empty() && mux.manifests.is_empty());
        mux.shutdown();
    }

    /// The launched claude is read as its hooks will read it, off the event
    /// loop, before its panel lands: one that reads unproven is killed and
    /// its spawn refused with the reason.
    #[tokio::test]
    async fn a_launched_claude_that_reads_unproven_is_refused() {
        use crate::agent::claude_proof::ClaudeProof;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.claude = ClaudeProof::scripted(
            || Ok(()),
            |_| Err("this OS's birth-env read failed for claude".into()),
        );
        mux.probe_claude_version();

        let (tx, mut rx) = oneshot::channel();
        mux.begin_spawn_role("reviewer".into(), here(false), None, None, None, tx);
        assert!(drain(&mut mux).await);
        let Some(ControlResponse::Error { message }) = reply_of(&mut rx) else {
            panic!("a refused spawn is answered with an error");
        };
        if !message.contains("birth-env") {
            assert!(message.contains("spawn"), "{message}");
            return; // no claude on PATH here: nothing launched to read
        }
        assert!(mux.panels.is_empty() && mux.manifests.is_empty());
        mux.shutdown();
    }
}
