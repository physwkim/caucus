//! A sub-host's answer to each panel spawn.
//!
//! A sub-host's daemon starts a panel or refuses it once the spawn reaches
//! it. Every sub-host spawn is registered as it is made, with what it was;
//! [`Multiplexer::settle_host_spawn`] alone acts on the answer. A
//! `spawn_role` or `restart_panel` on the control socket is answered with
//! that verdict, waiting at most [`HOST_GIT_WAIT`] for it. A refusal, or no
//! answer by then, undoes the spawn as a spawn that failed here is undone.

use std::time::Instant;

use tokio::sync::oneshot;
use tracing::warn;

use super::hosts::HOST_GIT_WAIT;
use super::spawn::Orphan;
use super::*;
use crate::mcp::protocol::ControlResponse;
use crate::session::record::PanelRecord;

/// What a spawn on a sub-host was. One that carries on an existing lane
/// holds that lane's record, which undoing it keeps for the next resume.
pub(crate) enum SpawnKind {
    /// A `spawn_role`: a new lane.
    Fresh,
    /// A `restart_panel` of the lane recorded so.
    Restart(Box<PanelRecord>),
    /// A restore on resume of the lane recorded so.
    Restore(Box<PanelRecord>),
}

impl SpawnKind {
    /// The tool undoing it answers for, and what its tasks are closed as.
    fn told(&self, host: &str, why: &str) -> (&'static str, String) {
        match self {
            Self::Fresh => ("spawn_role", "could not be started".to_string()),
            Self::Restart(_) => ("restart_panel", "could not be restarted".to_string()),
            Self::Restore(_) => (
                "resume",
                format!(
                    "could not be restored on resume: on host {host}: {why}, then resume again"
                ),
            ),
        }
    }

    /// The record of the lane it carries on; none for a new lane.
    fn into_lane(self) -> Option<PanelRecord> {
        match self {
            Self::Fresh => None,
            Self::Restart(record) | Self::Restore(record) => Some(*record),
        }
    }
}

/// A sub-host spawn its host has not answered.
pub(super) struct HostSpawn {
    pub(super) kind: SpawnKind,
    /// The control call answered with the host's verdict, and when it stops
    /// waiting for it.
    caller: Option<(oneshot::Sender<ControlResponse>, Instant)>,
}

/// The sub-host a panel is spawned on, and what the spawn is.
pub(crate) struct OnHost {
    pub(crate) name: String,
    pub(crate) kind: SpawnKind,
}

impl HostSpawn {
    pub(super) fn new(kind: SpawnKind) -> Self {
        Self { kind, caller: None }
    }
}

/// Why a sub-host spawn is undone.
enum Undo {
    /// The host refused it, so its agent never ran.
    Refused(String),
    /// No answer came while a caller waited, or before the panel ended.
    Unanswered(String),
}

impl Multiplexer {
    /// Answer a control call with `response`, unless it names a sub-host
    /// panel whose host has not answered its spawn: the call then waits for
    /// that answer ([`Self::settle_host_spawn`]).
    pub(crate) fn answer_when_started(
        &mut self,
        response: ControlResponse,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        if let ControlResponse::Spawned { panel } = &response
            && let Some(spawn) = self.hosts.spawning.get_mut(panel)
            && spawn.caller.is_none()
        {
            spawn.caller = Some((reply, Instant::now() + HOST_GIT_WAIT));
            return;
        }
        let _ = reply.send(response);
    }

    /// Settle every sub-host spawn whose host answered, whose caller has
    /// waited long enough, or whose panel is gone. Called once per
    /// event-loop tick.
    pub fn poll_host_spawns(&mut self) {
        let spawning: Vec<PanelId> = self.hosts.spawning.keys().copied().collect();
        for panel in spawning {
            self.settle_host_spawn(panel, false);
        }
    }

    /// Act on `panel`'s host's answer to its spawn. Started, a waiting
    /// caller is told so. Refused, or unanswered when its caller's wait is
    /// over or the panel `ended`, the spawn is undone. A panel removed
    /// meanwhile ends the wait. Whether it was undone.
    pub(super) fn settle_host_spawn(&mut self, panel: PanelId, ended: bool) -> bool {
        let Some(spawn) = self.hosts.spawning.get(&panel) else {
            return false;
        };
        let answer = self
            .panels
            .iter()
            .find(|p| p.id == panel)
            .map(|p| p.pty.spawn_answer());
        match answer {
            None => {
                self.end_host_spawn(panel, || {
                    ControlResponse::error(format!(
                        "panel {panel} was removed before its host answered its spawn"
                    ))
                });
                false
            }
            Some(Some(Ok(()))) => {
                self.end_host_spawn(panel, || ControlResponse::Spawned { panel });
                false
            }
            Some(Some(Err(why))) => self.undo_host_spawn(panel, Undo::Refused(why)),
            Some(None) => {
                let overdue = spawn
                    .caller
                    .as_ref()
                    .is_some_and(|(_, until)| Instant::now() >= *until);
                if overdue {
                    let why = format!("no answer in {}s", HOST_GIT_WAIT.as_secs());
                    self.undo_host_spawn(panel, Undo::Unanswered(why))
                } else if ended {
                    let why = "it ended before its host answered".to_string();
                    self.undo_host_spawn(panel, Undo::Unanswered(why))
                } else {
                    false
                }
            }
        }
    }

    /// Stop tracking `panel`'s spawn, telling a waiting caller `response`.
    fn end_host_spawn(&mut self, panel: PanelId, response: impl FnOnce() -> ControlResponse) {
        if let Some(HostSpawn {
            caller: Some((reply, _)),
            ..
        }) = self.hosts.spawning.remove(&panel)
        {
            let _ = reply.send(response());
        }
    }

    /// Undo `panel`'s spawn as one that failed here is undone: the panel
    /// goes and the roster is persisted once, with the record of the lane it
    /// carried on, if any, moved to [`Hosts::unrestored`](super::hosts::Hosts)
    /// in the same step; then its worktree goes, its tasks close, and a
    /// waiting caller gets the error. A kept lane keeps its branch; a new one
    /// its host refused leaves nothing, as no agent ran on it. A panel that
    /// cannot be taken down keeps all of it for the next tick. Whether it was
    /// undone.
    fn undo_host_spawn(&mut self, panel: PanelId, undo: Undo) -> bool {
        let Some(spawn) = self.hosts.spawning.remove(&panel) else {
            return false;
        };
        let detached = match self.take_panel(panel) {
            Ok(detached) => detached,
            Err(err) => {
                warn!(%panel, error = %format!("{err:#}"), "sub-host panel not taken down; retrying");
                self.hosts.spawning.insert(panel, spawn);
                return false;
            }
        };
        let host = detached.host.clone().unwrap_or_default();
        let (refused, why) = match undo {
            Undo::Refused(why) => (true, why),
            Undo::Unanswered(why) => (false, why),
        };
        let (tool, fate) = spawn.kind.told(&host, &why);
        let keeps_branch = self.keep_lane(spawn.kind) || !refused;
        warn!(%panel, %host, %why, "sub-host spawn undone");
        self.persist_record();
        if keeps_branch {
            self.retire_worktree(&detached);
        } else if let Some(path) = detached.worktree_path.clone() {
            self.dispose_worktrees(
                vec![Orphan {
                    host: detached.host.clone(),
                    path,
                    branch: detached.worktree_branch.clone(),
                    owner: None,
                    unrecorded_turns: Vec::new(),
                }],
                false,
            );
        }
        self.close_tasks_of(panel, &fate);
        if let Some((reply, _)) = spawn.caller {
            let _ = reply.send(ControlResponse::error(format!(
                "{tool}: host {host} did not start panel {panel}: {why}"
            )));
        }
        true
    }

    /// Keep for the next resume, in [`Hosts::unrestored`](super::hosts::Hosts),
    /// the lane a sub-host spawn of `kind` carried on that did not start:
    /// its host refused or never answered it, or it failed before reaching
    /// its host. Whether there was one; the caller persists.
    pub(super) fn keep_lane(&mut self, kind: SpawnKind) -> bool {
        let lane = kind.into_lane();
        let kept = lane.is_some();
        self.hosts.unrestored.extend(lane);
        kept
    }

    /// Answer every call still waiting on a sub-host's spawn, on shutdown.
    pub(super) fn abort_host_spawns(&mut self) {
        for (_, spawn) in self.hosts.spawning.drain() {
            if let Some((reply, _)) = spawn.caller {
                let _ = reply.send(ControlResponse::error(
                    "caucus multiplexer is shutting down",
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::agent::manifest::AgentManifest;
    use crate::panel::lifecycle::{Panel, PanelState};
    use crate::pty::{Pty, PtyCommand};
    use crate::role::spec::AgentCli;
    use crate::session::record::SessionRecord;
    use crate::session::runtime::test_support::*;
    use crate::term::{Grid, OutputCapture};

    /// A live claude panel with its manifest, and the record it has.
    fn live_lane(mux: &mut Multiplexer) -> (PanelId, PanelRecord) {
        let inner = area().inner();
        let id = PanelId::new();
        let pty = Pty::spawn(&PtyCommand::new("/bin/cat"), inner.width, inner.height).unwrap();
        let manifest = AgentManifest::new(
            mux.session.id,
            id,
            "reviewer",
            "reviewer-1",
            AgentCli::Claude,
            None,
        );
        mux.panels.push(Panel {
            id,
            role: "reviewer".to_string(),
            agent_id: manifest.agent_id,
            state: PanelState::Idle,
            worktree_path: None,
            pty,
            grid: Grid::new(80, 24),
            capture: OutputCapture::new(),
        });
        mux.manifests.insert(id, manifest);
        mux.persist_record();
        (id, mux.panel_record(id).unwrap())
    }

    /// How many lanes the session record on disk names with `record`'s agent.
    fn named(mux: &Multiplexer, record: &PanelRecord) -> usize {
        SessionRecord::read(&mux.session.root_dir)
            .unwrap()
            .panels
            .iter()
            .filter(|p| p.agent_id == record.agent_id)
            .count()
    }

    /// A refused restore's lane moves from the live panels to the records
    /// kept for the next resume in one step, persisted once, so the session
    /// record names it exactly once. A panel that cannot be taken down (here,
    /// one no longer live) leaves its record where it was, for the next try.
    #[tokio::test]
    async fn a_refused_restore_lane_is_in_one_place() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let (id, record) = live_lane(&mut mux);
        let refused = || Undo::Refused("refused".into());
        let restore = || HostSpawn::new(SpawnKind::Restore(Box::new(record.clone())));

        let ghost = PanelId::new();
        mux.hosts.spawning.insert(ghost, restore());
        assert!(!mux.undo_host_spawn(ghost, refused()));
        assert!(mux.hosts.spawning.contains_key(&ghost));
        assert!(mux.hosts.unrestored.is_empty());
        assert_eq!(mux.panels.len(), 1);
        assert_eq!(named(&mux, &record), 1);

        mux.hosts.spawning.insert(id, restore());
        assert!(mux.undo_host_spawn(id, refused()));
        assert!(mux.panels.is_empty());
        assert!(!mux.hosts.spawning.contains_key(&id));
        assert_eq!(mux.hosts.unrestored, vec![record.clone()]);
        assert_eq!(named(&mux, &record), 1);
        mux.shutdown();
    }

    /// A sub-host spawn that fails before reaching its host keeps the lane it
    /// carried on and writes no session record: its caller writes it, once
    /// every lane it holds aside (a restore poll's waiting ones) is back.
    #[tokio::test]
    async fn a_spawn_failing_before_its_host_leaves_the_record_to_its_caller() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let (id, record) = live_lane(&mut mux);
        mux.take_panel(id).unwrap();
        let file = mux
            .session
            .root_dir
            .join(crate::session::record::SESSION_RECORD_FILE);
        std::fs::remove_file(&file).unwrap();

        let on = OnHost {
            name: "nowhere".into(),
            kind: SpawnKind::Restore(Box::new(record.clone())),
        };
        let spawned = mux.spawn_panel_resume(
            "reviewer",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(on),
        );
        assert!(spawned.is_err());
        assert_eq!(mux.hosts.unrestored, vec![record.clone()]);
        assert!(!file.exists(), "the failed spawn wrote the session record");

        mux.persist_record();
        assert_eq!(named(&mux, &record), 1);
        mux.shutdown();
    }

    /// Undoing a restart keeps the lane it restarted for the next resume, as
    /// undoing a restore does, refused or unanswered alike; a refused new
    /// lane leaves no record.
    #[tokio::test]
    async fn an_undone_spawn_keeps_only_the_lane_it_carried_on() {
        type Kind = fn(PanelRecord) -> SpawnKind;
        let kinds: [(&str, Kind, bool); 3] = [
            ("spawn_role", |_| SpawnKind::Fresh, false),
            ("restart", |r| SpawnKind::Restart(Box::new(r)), true),
            ("restore", |r| SpawnKind::Restore(Box::new(r)), true),
        ];
        for (name, kind, kept) in kinds {
            for undo in [
                Undo::Refused("refused".into()),
                Undo::Unanswered("silent".into()),
            ] {
                let tmp = TempDir::new().unwrap();
                let mut mux = mux(&tmp);
                let (id, record) = live_lane(&mut mux);
                mux.hosts
                    .spawning
                    .insert(id, HostSpawn::new(kind(record.clone())));
                assert!(mux.undo_host_spawn(id, undo), "{name}");
                assert!(mux.panels.is_empty(), "{name}");
                let left = if kept {
                    vec![record.clone()]
                } else {
                    Vec::new()
                };
                assert_eq!(mux.hosts.unrestored, left, "{name}");
                assert_eq!(named(&mux, &record), usize::from(kept), "{name}");
                mux.shutdown();
            }
        }
    }
}
