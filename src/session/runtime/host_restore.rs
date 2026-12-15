//! Sub-host panels coming back on `caucus resume`.
//!
//! A sub-host panel can only come back once its host's link connects, which
//! is after the rest of the roster is rebuilt. A panel the host still runs
//! (main went away without killing it) is re-adopted: same panel, same
//! agent, its output replayed. Any other starts again on the host, resuming
//! its conversation, in a worktree checked out again on its lane's branch,
//! which the host kept. Until then the panel stays in the session record as
//! it was. The panels to re-adopt are known before the links start, and a
//! link kills every other panel its host still has for the session.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use tracing::{info, warn};

use super::hosts::{HostRepo, within};
use super::spawn::Orphan;
use super::*;
use crate::agent::manifest::{self, AgentManifest};
use crate::host::LinkStatus;
use crate::session::id::AgentId;
use crate::session::record::PanelRecord;

/// A recorded sub-host panel not back yet.
pub(super) struct HostRestore {
    host: String,
    /// The agent the panel ran.
    agent: AgentId,
    /// Its manifest as the earlier main left it; `None` if unreadable.
    old: Option<AgentManifest>,
    /// What the session record keeps for it meanwhile.
    pub(super) record: PanelRecord,
    stage: Stage,
    /// Its wait until a claude may start on its host.
    pub(super) hooks: HooksWait,
}

/// How long a sub-host claude panel waits for its host's caucus hooks and
/// proven claude before its tasks are closed and it is left for the next
/// resume: the host reports them only as its link connects.
const HOOKS_WAIT: Duration = Duration::from_secs(60);

/// A sub-host claude panel's wait until a claude may start on its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HooksWait {
    /// It was never found refused.
    None,
    /// It was found refused; it waits until then.
    Until(Instant),
}

#[cfg(test)]
impl HostRestore {
    /// Whether it went past its host's checks to check its lane out again.
    pub(super) fn checking_out(&self) -> bool {
        matches!(self.stage, Stage::Checkout(_) | Stage::CheckedOut(_))
    }

    /// Whether its host answered the checkout, not yet taken.
    pub(super) fn checkout_answered(&self) -> bool {
        matches!(&self.stage, Stage::Checkout(rx) if !rx.is_empty())
    }
}

/// What a restore's wait for its host's claude lets it do.
enum ClaudeWait {
    Start(HostRestore),
    /// What [`Multiplexer::poll_host_restores`] keeps: the restore while it
    /// waits, nothing once it is given up.
    Hold(Option<HostRestore>),
}

enum Stage {
    /// Waiting for the host to connect.
    Linking,
    /// The host is checking the lane's branch out again.
    Checkout(oneshot::Receiver<Result<PathBuf, String>>),
    /// Checked out at this path; the launch waits for the host to connect.
    CheckedOut(PathBuf),
}

impl Multiplexer {
    /// Bring `record`'s panel back on `host` once that host connects
    /// ([`Multiplexer::poll_host_restores`]). Only before the host's link
    /// starts ([`Multiplexer::connect_hosts`]).
    pub(super) fn restore_host_panel(&mut self, host: String, record: PanelRecord) {
        let Some(agent) = record.agent_id else {
            warn!(role = %record.role, %host, "sub-host panel recorded by an older caucus; not restored");
            return;
        };
        let old = match manifest::read(&self.session.root_dir, agent) {
            Ok(manifest) => Some(manifest),
            Err(err) => {
                warn!(role = %record.role, error = %err, "sub-host panel's manifest unreadable; starting it again");
                None
            }
        };
        info!(role = %record.role, %host, "sub-host panel waits for its host to connect");
        self.hosts.restores.push(HostRestore {
            host,
            agent,
            old,
            record,
            stage: Stage::Linking,
            hooks: HooksWait::None,
        });
    }

    /// The panels waiting to come back on `host` that it may still run.
    pub(super) fn host_adoptions(&self, host: &str) -> HashSet<PanelId> {
        self.hosts
            .restores
            .iter()
            .filter(|r| r.host == host)
            .filter_map(|r| r.old.as_ref().map(|m| m.panel_id))
            .collect()
    }

    /// Advance every waiting sub-host panel whose host is connected. Called
    /// once per event-loop tick.
    pub fn poll_host_restores(&mut self) {
        if self.hosts.restores.is_empty() {
            return;
        }
        let restores = std::mem::take(&mut self.hosts.restores);
        let polled = restores.len();
        let waiting: Vec<_> = restores
            .into_iter()
            .filter_map(|restore| self.poll_host_restore(restore))
            .collect();
        // The record holds the panels still waiting, so it is written only
        // once they are back in the list.
        let changed = waiting.len() != polled;
        self.hosts.restores = waiting;
        if changed {
            self.persist_record();
        }
    }

    /// Advance `restore`; it is handed back while it still waits.
    fn poll_host_restore(&mut self, mut restore: HostRestore) -> Option<HostRestore> {
        if let Stage::Checkout(rx) = &mut restore.stage {
            match rx.try_recv() {
                Ok(Ok(path)) => restore.stage = Stage::CheckedOut(path),
                Err(oneshot::error::TryRecvError::Empty) => return Some(restore),
                Ok(Err(err)) => return self.give_up(restore, &err),
                Err(oneshot::error::TryRecvError::Closed) => {
                    return self.give_up(restore, "checkout task ended without an answer");
                }
            }
        }
        let Ok(repo) = self.host_repo(&restore.host) else {
            return self.give_up(restore, "hosts.toml no longer names its host");
        };
        let LinkStatus::Connected(info) = repo.link.status() else {
            return Some(restore);
        };
        if let Stage::CheckedOut(path) = &restore.stage {
            let path = path.clone();
            let restore = match self.wait_for_claude(restore, &info) {
                ClaudeWait::Start(restore) => restore,
                ClaudeWait::Hold(waiting) => return waiting,
            };
            return self.relaunch(restore, Some(path));
        }

        let old = restore.old.clone();
        if let Some(old) = old
            .as_ref()
            .filter(|m| info.panels.iter().any(|p| p.id == m.panel_id && !p.exited))
        {
            let branch = restore.record.worktree_branch.clone();
            return match self.adopt_panel(&repo.link, old.clone(), branch) {
                Ok(panel) => {
                    info!(%panel, host = %restore.host, "re-adopted a sub-host panel");
                    None
                }
                Err(err) => {
                    warn!(host = %restore.host, error = %format!("{err:#}"), "sub-host panel not adopted; retrying");
                    Some(restore)
                }
            };
        }
        // Before the panel is touched.
        let mut restore = match self.wait_for_claude(restore, &info) {
            ClaudeWait::Start(restore) => restore,
            ClaudeWait::Hold(waiting) => return waiting,
        };
        // The host may still hold the panel's exited remains.
        if let Some(old) = &old {
            repo.link.kill(old.panel_id);
        }
        let Some(branch) = restore.record.worktree_branch.clone() else {
            return self.relaunch(restore, None);
        };
        let path = old.and_then(|m| m.worktree_path).unwrap_or_else(|| {
            restore
                .record
                .resume_worktree_path(&repo.dir, self.session.id)
        });
        restore.stage = Stage::Checkout(self.check_out_lane(&restore.host, repo, path, branch));
        Some(restore)
    }

    /// The wait every sub-host claude passes before it starts again: it
    /// starts only where its hooks are and its daemon proved it, and
    /// meanwhile it waits as for its host. Past [`HOOKS_WAIT`] its tasks are
    /// closed and its record is kept for the next resume. Let through, its
    /// wait ends, so a later refusal waits a whole [`HOOKS_WAIT`] again.
    fn wait_for_claude(
        &mut self,
        mut restore: HostRestore,
        info: &crate::host::HostInfo,
    ) -> ClaudeWait {
        let record = &restore.record;
        let refused = self
            .relaunch_plan(&record.role, record.agent_cli, None, None)
            .claude
            .then(|| {
                info.claude_hooks
                    .clone()
                    .and(info.claude_proof.clone())
                    .err()
            })
            .flatten();
        let Some(why) = refused else {
            restore.hooks = HooksWait::None;
            return ClaudeWait::Start(restore);
        };
        match restore.hooks {
            HooksWait::None => {
                warn!(host = %restore.host, role = %record.role, %why, "sub-host claude panel waits until its claude may start on its host");
                restore.hooks = HooksWait::Until(Instant::now() + HOOKS_WAIT);
                ClaudeWait::Hold(Some(restore))
            }
            HooksWait::Until(until) if Instant::now() >= until => {
                let fate = format!(
                    "could not be restored on resume: on host {}: {why}, then resume again",
                    restore.host
                );
                warn!(role = %record.role, %fate, "sub-host claude panel not started");
                if let Some(old) = record.panel_id {
                    self.close_tasks_of(old, &fate);
                }
                let record = self.remove_checkout(restore);
                self.hosts.unrestored.push(record);
                ClaudeWait::Hold(None)
            }
            HooksWait::Until(_) => ClaudeWait::Hold(Some(restore)),
        }
    }

    /// Have the host check `branch` out at `path` again. The answer comes on
    /// the returned receiver; a worktree it can no longer be delivered on is
    /// removed, its branch kept.
    fn check_out_lane(
        &mut self,
        host: &str,
        repo: HostRepo,
        path: PathBuf,
        branch: String,
    ) -> oneshot::Receiver<Result<PathBuf, String>> {
        let HostRepo { link, dir, .. } = repo;
        let host = host.to_string();
        let (tx, rx) = oneshot::channel();
        self.spawn_host_task(async move {
            let made = within(link.add_worktree(&dir, &path, &branch))
                .await
                .map_err(|err| format!("worktree on host {host}: {err}"));
            if let Err(Ok(path)) = tx.send(made)
                && let Err(err) = within(link.remove_worktree(&dir, &path, None)).await
            {
                warn!(%host, path = %path.display(), error = %err, "unclaimed sub-host worktree not removed");
            }
        });
        rx
    }

    /// Start the panel again on its host, in `path` if it had a worktree.
    fn relaunch(&mut self, restore: HostRestore, path: Option<PathBuf>) -> Option<HostRestore> {
        let HostRestore {
            host,
            agent,
            record,
            ..
        } = restore;
        let branch = path
            .is_some()
            .then(|| record.worktree_branch.clone())
            .flatten();
        let relaunch = self.relaunch_plan(
            &record.role,
            record.agent_cli,
            record.model.clone(),
            record.claude_session_id.clone(),
        );
        let resumed = relaunch.resume.is_some();
        let spawned = self.spawn_panel_resume(
            &record.role,
            relaunch.agent_cli,
            relaunch.model,
            path.clone(),
            branch.clone(),
            relaunch.resume,
            None,
            Some(host.clone()),
        );
        match spawned {
            Ok(panel) => {
                info!(%panel, %host, role = %record.role, "restarted a sub-host panel");
                self.rebind_tasks(record.panel_id, panel, resumed);
            }
            Err(err) => {
                warn!(%host, role = %record.role, error = %format!("{err:#}"), "sub-host panel not restored");
                if let Some(old) = record.panel_id {
                    self.close_tasks_of(old, "could not be restored on resume");
                }
                // The branch holds the earlier agent's work: only the
                // checkout goes.
                if let Some(path) = path {
                    self.dispose_worktrees(
                        vec![Orphan {
                            host: Some(host),
                            path,
                            branch,
                            owner: Some(agent),
                            unrecorded_turns: Vec::new(),
                        }],
                        false,
                    );
                }
            }
        }
        None
    }

    /// Drop `restore`, removing any worktree checked out for it (its branch
    /// is kept).
    fn give_up(&mut self, restore: HostRestore, why: &str) -> Option<HostRestore> {
        warn!(
            host = %restore.host,
            role = %restore.record.role,
            branch = restore.record.worktree_branch.as_deref().unwrap_or(""),
            error = %why,
            "sub-host panel not restored"
        );
        if let Some(old) = restore.record.panel_id {
            self.close_tasks_of(old, "could not be restored on resume");
        }
        self.remove_checkout(restore);
        None
    }

    /// Remove the worktree checked out for `restore`, its branch kept; its
    /// record is handed back.
    fn remove_checkout(&mut self, restore: HostRestore) -> PanelRecord {
        if let Stage::CheckedOut(path) = restore.stage {
            self.dispose_worktrees(
                vec![Orphan {
                    host: Some(restore.host),
                    path,
                    branch: restore.record.worktree_branch.clone(),
                    owner: Some(restore.agent),
                    unrecorded_turns: Vec::new(),
                }],
                false,
            );
        }
        restore.record
    }

    /// Stop bringing sub-host panels back, on shutdown. They stay in the
    /// record already written; a worktree checked out for one is removed, its
    /// branch kept.
    pub(super) fn abort_host_restores(&mut self) {
        let mut orphans = Vec::new();
        for restore in std::mem::take(&mut self.hosts.restores) {
            let path = match restore.stage {
                Stage::Linking => None,
                Stage::Checkout(mut rx) => {
                    rx.close();
                    rx.try_recv().ok().and_then(Result::ok)
                }
                Stage::CheckedOut(path) => Some(path),
            };
            orphans.extend(path.map(|path| Orphan {
                host: Some(restore.host),
                path,
                branch: restore.record.worktree_branch,
                owner: Some(restore.agent),
                unrecorded_turns: Vec::new(),
            }));
        }
        self.dispose_worktrees(orphans, true);
    }
}
