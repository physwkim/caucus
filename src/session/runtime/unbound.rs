//! Unbound signal resolution (`docs/design.md` §7.8).
//!
//! The exact signal path names its panel via the `CAUCUS_*` env caucus injects
//! at spawn — inherited process state. Claude Code can move a live
//! conversation into a process that inherited nothing from the panel's PTY:
//! the `claude daemon` re-hosts sessions across auto-update restarts and crash
//! recovery. The hook still fires there, posts an [`UnboundSignal`] to every
//! live caucus socket (`caucus signal post --discover`), and this module is
//! the server half: the single owner of the unbound→bound conversion.
//!
//! An unbound signal is a panel's own only when its conversation id is the one
//! that panel's manifest holds, on the host it came through: the same
//! conversation, which lost only its env. Its Stop then settles the panel and
//! its prompt submit counts, as the panel's own claude's do. Nothing else
//! proves it: a fork's fresh id, or a transcript that names a panel's
//! conversation as its parent, claims no panel, and the signal changes
//! nothing (the server answers allow).

use tracing::debug;

use super::*;
use crate::role::spec::AgentCli;
use crate::signal::{
    HookClaude, LifecycleKind, LifecycleSignal, StartedBy, StopDirective, TurnSignal, UnboundKind,
    UnboundSignal,
};

/// What a turn signal is to the panel it names ([`Multiplexer::turn_claim`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnClaim {
    /// Another claude's: proven so, or its transcript names the claude that
    /// launched it. Dropped, and its hook allowed.
    Foreign,
    /// The panel's turn. `moves`: its conversation becomes the panel's.
    Panel { moves: bool },
}

/// Whose a hook signal posted under a panel's env is
/// ([`Multiplexer::signal_owner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SignalOwner {
    /// The own claude of a panel known to run claude: born from no claude.
    Panel,
    /// A claude the panel's agent started: dropped.
    Nested,
    /// The hook could not tell, or the panel's agent is not known: its turn
    /// signals count for the panel, but its submits are dropped and neither
    /// its Stop nor its `SessionStart` moves the conversation.
    Unproven,
}

impl Multiplexer {
    /// Whose a signal from `claude` is, posted under `panel`'s env. That env
    /// names the panel, but every process the agent starts inherits it, so a
    /// `claude` the agent runs posts under the panel too. Such a claude was
    /// started from another, which a panel's own never is, and a claude in a
    /// panel whose agent is not one is never its own (`docs/design.md` §7.10).
    pub(super) fn signal_owner(&self, panel: PanelId, claude: Option<HookClaude>) -> SignalOwner {
        let Some(claude) = claude else {
            return SignalOwner::Unproven;
        };
        match self.manifests.get(&panel).map(|m| m.agent_cli) {
            Some(AgentCli::Claude) => {}
            Some(_) => return SignalOwner::Nested,
            None => return SignalOwner::Unproven,
        }
        match claude.started_by {
            Some(StartedBy::NoClaude) => SignalOwner::Panel,
            Some(StartedBy::Claude(_)) => SignalOwner::Nested,
            None => SignalOwner::Unproven,
        }
    }

    /// What `signal` is to its panel. Without proof its message counts
    /// unless its transcript shows a claude launched it, as a wrong message
    /// costs a turn; its conversation moves only when proven, by the claude
    /// itself or by a transcript that carries the panel's conversation on, as
    /// a wrong one is what a relaunch resumes. A sub-host panel's transcript
    /// is not here to read.
    pub(super) fn turn_claim(&self, signal: &TurnSignal) -> TurnClaim {
        match self.signal_owner(signal.panel_id, signal.claude) {
            SignalOwner::Panel => return TurnClaim::Panel { moves: true },
            SignalOwner::Nested => return TurnClaim::Foreign,
            SignalOwner::Unproven => {}
        }
        let current = self
            .manifests
            .get(&signal.panel_id)
            .and_then(|m| m.claude_session_id());
        if current.is_some() && signal.conversation() == current {
            return TurnClaim::Panel { moves: true };
        }
        let local = self
            .panels
            .iter()
            .find(|p| p.id == signal.panel_id)
            .is_some_and(|p| p.pty.host().is_none());
        let lineage = signal
            .transcript_path
            .as_deref()
            .filter(|_| local)
            .and_then(lineage);
        match lineage {
            Some(lineage) if lineage.launched => TurnClaim::Foreign,
            lineage => TurnClaim::Panel {
                moves: current
                    .zip(lineage)
                    .is_some_and(|(current, lineage)| lineage.carries.iter().any(|c| c == current)),
            },
        }
    }

    /// Ingest a lifecycle signal: another claude's is dropped
    /// ([`Self::signal_owner`]). Only the panel's own claude, proven,
    /// can submit to it or, by its `SessionStart`, move it to another
    /// conversation: `/clear` began one, a resume continued one, or the
    /// panel had none recorded.
    pub(super) fn handle_bound_lifecycle(&mut self, sig: LifecycleSignal) {
        let owner = self.signal_owner(sig.panel_id, sig.claude);
        if owner == SignalOwner::Nested {
            debug!(
                panel = %sig.panel_id,
                claude = ?sig.claude,
                "lifecycle signal of a claude the panel runs; dropped"
            );
            return;
        }
        if let LifecycleKind::PromptSubmit { prompt_id, sends } = sig.kind {
            if owner == SignalOwner::Panel {
                self.handle_prompt_submit(sig.panel_id, prompt_id, &sends, sig.entered);
            } else {
                debug!(
                    panel = %sig.panel_id,
                    claude = ?sig.claude,
                    "submit of a claude not proven the panel's own; dropped"
                );
            }
            return;
        }
        if owner == SignalOwner::Panel
            && let LifecycleKind::SessionStart { source } = &sig.kind
        {
            self.follow_conversation(sig.panel_id, &sig.raw_hook_payload, source);
        }
        self.handle_lifecycle(sig);
    }

    /// Ingest an [`UnboundSignal`]: the panel whose conversation it names, if
    /// any, takes it as its own claude's. A signal that names no panel's
    /// conversation drops `reply`, which the server answers as allow — the
    /// posting hook proceeds untouched.
    ///
    /// The reply slot is passed through only for the **main** panel's Stop,
    /// mirroring the exact path where `CAUCUS_HOOK_REPLY=1` is injected into
    /// the main panel alone; every gate `handle_signal_with_reply` applies
    /// (compose hold, alternation) applies here unchanged.
    ///
    /// `source` is the sub-host the signal came through (`None`: this
    /// machine); only panels running there can claim it.
    pub fn handle_unbound_signal(
        &mut self,
        sig: UnboundSignal,
        reply: Option<tokio::sync::oneshot::Sender<StopDirective>>,
        source: Option<&str>,
    ) {
        let Some(panel_id) = sig
            .claude_session_id
            .as_deref()
            .and_then(|sid| self.panel_by_claude_session_id(sid, source))
        else {
            return;
        };
        let entered = match source {
            None => self.entered_here(panel_id, sig.fired_ns, crate::pty::EnterEdge::Written),
            Some(_) => sig.entered,
        };
        let kind = match sig.kind {
            UnboundKind::PromptSubmit { prompt_id, sends } => {
                return self.handle_prompt_submit(panel_id, prompt_id, &sends, entered);
            }
            UnboundKind::Turn(kind) => kind,
        };
        let wants_reply = Some(panel_id) == self.main_panel_id;
        let bound = TurnSignal {
            session_id: self.session.id,
            panel_id,
            ts: sig.ts,
            kind,
            last_message: sig.last_message,
            transcript_path: sig.transcript_path,
            wants_reply,
            claude: None,
            sends_taken: sig.sends_taken,
            fired_ns: sig.fired_ns,
            entered,
            raw_hook_payload: sig.raw_hook_payload,
        };
        self.handle_signal_with_reply(bound, if wants_reply { reply } else { None });
    }

    /// The panel on `host` whose manifest holds `sid` as its Claude
    /// conversation id.
    fn panel_by_claude_session_id(&self, sid: &str, host: Option<&str>) -> Option<PanelId> {
        self.manifests
            .iter()
            .find(|&(&id, m)| m.claude_session_id() == Some(sid) && self.panel_runs_on(id, host))
            .map(|(&id, _)| id)
    }
}

/// The most of a transcript [`lineage`] reads: its `derived-from` record
/// comes with the conversation's first records.
const TRANSCRIPT_HEAD_CAP: u64 = 4 * 1024 * 1024;

/// What a transcript's `derived-from` record, the last in its head as Claude
/// Code keeps the last, says of its conversation.
struct Lineage {
    /// It names a claude that launched this one (`via: subprocess`). Such a
    /// claude can carry its launcher's own `clear` lineage with it.
    launched: bool,
    /// The conversations a `/clear` or a compaction carried on into it.
    carries: Vec<String>,
}

fn lineage(path: &std::path::Path) -> Option<Lineage> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(TRANSCRIPT_HEAD_CAP).read_to_end(&mut head))
        .ok()?;
    let record = head
        .split(|&b| b == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .find(|r| r.get("type").and_then(serde_json::Value::as_str) == Some("derived-from"))?;
    let sessions = record.get("sessions")?.as_array()?;
    fn via(s: &serde_json::Value) -> Option<&str> {
        s.get("via").and_then(serde_json::Value::as_str)
    }
    Some(Lineage {
        launched: sessions.iter().any(|s| via(s) == Some("subprocess")),
        carries: sessions
            .iter()
            .filter(|s| matches!(via(s), Some("clear" | "compact")))
            .filter_map(|s| s.get("id")?.as_str().map(str::to_owned))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::derive_state::DerivedState;
    use crate::agent::manifest::AgentManifest;
    use crate::panel::lifecycle::{Panel, PanelState};
    use crate::role::spec::AgentCli;
    use crate::session::id::AgentId;
    use crate::session::runtime::test_support::*;
    use crate::signal::{SignalEvent, TurnKind};
    use tempfile::TempDir;

    /// Insert a hermetic `/bin/cat` panel (no real agent CLI needed).
    fn push_cat_panel(mux: &mut Multiplexer, role: &str, state: PanelState) -> PanelId {
        use crate::pty::{Pty, PtyCommand};
        use crate::term::{Grid, OutputCapture};
        let id = PanelId::new();
        let inner = area().inner();
        let pty = Pty::spawn(&PtyCommand::new("/bin/cat"), inner.width, inner.height).unwrap();
        mux.panels.push(Panel {
            id,
            role: role.to_string(),
            agent_id: AgentId::new(),
            state,
            worktree_path: None,
            pty,
            grid: Grid::new(inner.width as usize, inner.height as usize),
            capture: OutputCapture::new(),
        });
        mux.rebuild_layout_tree();
        id
    }

    /// A panel plus a manifest that already knows `claude_sid` — the state
    /// every env-path signal (or a resumed spawn) leaves behind.
    fn panel_with_known_id(mux: &mut Multiplexer, claude_sid: &str) -> PanelId {
        let id = push_cat_panel(mux, "reviewer", PanelState::Working);
        let mut mf = AgentManifest::new(
            mux.session.id,
            id,
            "reviewer",
            "reviewer-1",
            AgentCli::Claude,
            None,
        );
        mf.claude_session_id = Some(claude_sid.to_string());
        mux.manifests.insert(id, mf);
        id
    }

    /// An unbound Stop whose payload names `sid` and `transcript` — what
    /// `caucus signal post --discover` builds from a real hook payload.
    fn unbound_stop(sid: &str, transcript: Option<&std::path::Path>) -> UnboundSignal {
        let mut payload = serde_json::json!({ "session_id": sid });
        if let Some(t) = transcript {
            payload["transcript_path"] = serde_json::json!(t.display().to_string());
        }
        UnboundSignal::now(
            UnboundKind::Turn(TurnKind::Stop),
            Some("done".into()),
            payload,
        )
    }

    /// Rule 1: the daemon re-hosted the same conversation (env lost, id kept).
    /// The unbound Stop settles the panel exactly as the env path would.
    #[tokio::test]
    async fn unbound_with_a_known_conversation_id_settles_the_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-known");

        mux.handle_unbound_signal(unbound_stop("conv-known", None), None, None);

        assert_eq!(
            mux.panels.iter().find(|p| p.id == id).unwrap().state(),
            PanelState::Idle,
            "an exact-id unbound Stop must settle the panel"
        );
        assert_eq!(mux.manifests[&id].derived_state(), DerivedState::Idle);
        mux.shutdown();
    }

    /// No conversation id in the payload → nothing to match.
    #[tokio::test]
    async fn unbound_without_a_conversation_id_is_unclaimed() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-known");

        let sig = UnboundSignal::now(
            UnboundKind::Turn(TurnKind::Stop),
            None,
            serde_json::json!({}),
        );
        mux.handle_unbound_signal(sig, None, None);

        assert_eq!(
            mux.panels.iter().find(|p| p.id == id).unwrap().state(),
            PanelState::Working
        );
        mux.shutdown();
    }

    /// A resolved **main** panel keeps the hook-reply channel: a due
    /// deliverable (here a queued question notice) rides back on the unbound
    /// signal's reply slot exactly as on the env path — a re-hosted main loses
    /// neither its signals nor its round/notice delivery.
    #[tokio::test]
    async fn unbound_main_stop_rides_the_reply_slot() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = panel_with_known_id(&mut mux, "conv-main");
        mux.main_panel_id = Some(main);
        mux.enqueue_question_notice(PanelId::new(), "reviewer".into(), "which API?".into());

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        mux.handle_unbound_signal(unbound_stop("conv-main", None), Some(tx), None);

        let StopDirective::Deliver { reason } = rx.try_recv().expect("directive must be sent");
        assert!(
            reason.contains("which API?"),
            "the queued notice rides the unbound reply: {reason}"
        );
        mux.shutdown();
    }

    /// A resolved **sub** panel never consumes the reply slot: it is dropped
    /// (allow) even though the server attached one, mirroring the env path
    /// where only the main panel gets `CAUCUS_HOOK_REPLY=1`.
    #[tokio::test]
    async fn unbound_sub_stop_drops_the_reply_slot() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = push_cat_panel(&mut mux, "main", PanelState::Working);
        mux.main_panel_id = Some(main);
        let sub = panel_with_known_id(&mut mux, "conv-sub");
        mux.enqueue_question_notice(PanelId::new(), "reviewer".into(), "pending?".into());

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        mux.handle_unbound_signal(unbound_stop("conv-sub", None), Some(tx), None);

        assert!(
            rx.try_recv().is_err(),
            "a sub panel's unbound Stop must drop the reply (allow)"
        );
        assert_eq!(
            mux.panels.iter().find(|p| p.id == sub).unwrap().state(),
            PanelState::Idle,
            "the sub panel still settles"
        );
        mux.shutdown();
    }

    /// A Stop as a hook posts it with the panel's inherited env, from
    /// `claude`.
    fn env_stop(
        mux: &Multiplexer,
        panel: PanelId,
        claude: Option<HookClaude>,
        payload: serde_json::Value,
    ) -> SignalEvent {
        let mut signal = TurnSignal::now(
            mux.session.id,
            panel,
            TurnKind::Stop,
            Some("mcp__alpha__alpha_ping".into()),
            payload,
        );
        signal.claude = claude;
        SignalEvent::Turn(signal)
    }

    /// A `/clear`'s `SessionStart` of `sid` from `claude`.
    fn env_clear(
        mux: &Multiplexer,
        panel: PanelId,
        claude: Option<HookClaude>,
        sid: &str,
    ) -> SignalEvent {
        env_start(mux, panel, claude, "clear", sid)
    }

    /// A `SessionStart` from `source` of `sid` from `claude`.
    fn env_start(
        mux: &Multiplexer,
        panel: PanelId,
        claude: Option<HookClaude>,
        source: &str,
        sid: &str,
    ) -> SignalEvent {
        let mut signal = LifecycleSignal::now(
            mux.session.id,
            panel,
            crate::signal::LifecycleKind::SessionStart {
                source: source.into(),
            },
            serde_json::json!({ "session_id": sid }),
        );
        signal.claude = claude;
        SignalEvent::Lifecycle(signal)
    }

    /// A panel's own claude, and a claude it started.
    fn claudes() -> (Option<HookClaude>, Option<HookClaude>) {
        let own = HookClaude {
            pid: 100,
            started_by: Some(StartedBy::NoClaude),
        };
        let nested = HookClaude {
            pid: 200,
            started_by: Some(StartedBy::Claude(100)),
        };
        (Some(own), Some(nested))
    }

    fn state_of(mux: &Multiplexer, panel: PanelId) -> PanelState {
        mux.panels.iter().find(|p| p.id == panel).unwrap().state()
    }

    /// A `claude -p` the main worker runs inherits its panel's env, so its
    /// Stop arrives naming the main panel, from its own pid: the panel stays
    /// working, the hook reply carries no round, and nothing reaches the
    /// manifest or the lane-event stream. The panel's own Stop then settles
    /// it.
    #[tokio::test]
    async fn a_nested_claude_signal_does_not_count_for_its_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = panel_with_known_id(&mut mux, "conv-main");
        mux.main_panel_id = Some(main);
        mux.enqueue_question_notice(PanelId::new(), "reviewer".into(), "which API?".into());
        let (own, nested) = claudes();
        let mut lanes = crate::agent::lane_bus::subscribe();

        let payload = serde_json::json!({ "session_id": "conv-nested" });
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        mux.ingest_signal(env_stop(&mux, main, nested, payload), Some(tx), None);

        assert_eq!(state_of(&mux, main), PanelState::Working);
        assert!(rx.try_recv().is_err(), "no round rides a nested hook");
        let manifest = &mux.manifests[&main];
        assert!(
            !manifest
                .lane_events
                .iter()
                .any(|e| e.kind == crate::agent::lane_event::LaneEventKind::TurnCompleted),
            "{:?}",
            manifest.lane_events
        );
        assert_eq!(manifest.claude_session_id(), Some("conv-main"));
        assert_eq!(manifest.last_message, None);
        while let Ok(record) = lanes.try_recv() {
            assert_ne!(record.panel_id, main, "nothing published for the panel");
        }

        let payload = serde_json::json!({ "session_id": "conv-main" });
        mux.ingest_signal(env_stop(&mux, main, own, payload), None, None);
        assert_eq!(state_of(&mux, main), PanelState::Idle);
        mux.shutdown();
    }

    /// `claude`'s submit of a prompt on `panel` into the turn `prompt_id`.
    fn env_submit(
        mux: &Multiplexer,
        panel: PanelId,
        claude: Option<HookClaude>,
        prompt_id: &str,
    ) -> SignalEvent {
        let mut signal = LifecycleSignal::now(
            mux.session.id,
            panel,
            crate::signal::LifecycleKind::PromptSubmit {
                prompt_id: Some(prompt_id.into()),
                sends: Vec::new(),
            },
            serde_json::Value::Null,
        );
        signal.claude = claude;
        SignalEvent::Lifecycle(signal)
    }

    /// `claude`'s Stop on `panel`.
    fn env_stop_main(mux: &Multiplexer, panel: PanelId, claude: Option<HookClaude>) -> SignalEvent {
        let payload = serde_json::json!({ "session_id": "conv-main" });
        env_stop(mux, panel, claude, payload)
    }

    /// A claude the panel runs submits and stops under the panel's env too:
    /// neither opens nor ends the panel's turn.
    #[tokio::test]
    async fn a_nested_claudes_hooks_leave_the_panel_alone() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-main");
        mux.panels.iter_mut().find(|p| p.id == id).unwrap().state = PanelState::Idle;
        let (own, nested) = claudes();

        mux.ingest_signal(env_submit(&mux, id, nested, "n1"), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.ingest_signal(env_submit(&mux, id, own, "p1"), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.ingest_signal(env_stop_main(&mux, id, nested), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.ingest_signal(env_stop_main(&mux, id, own), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// Only a submit of a claude panel's own claude, proven, opens a turn:
    /// one the hook could not prove the panel's is dropped, though its Stop
    /// counts; on a codex panel or one not known to run claude no submit
    /// opens a turn, proven or not.
    #[tokio::test]
    async fn a_submit_counts_only_from_a_proven_own_claude() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let (own, _) = claudes();
        let claude = panel_with_known_id(&mut mux, "conv-main");
        let codex = push_cat_panel(&mut mux, "worker", PanelState::Working);
        let mf = AgentManifest::new(
            mux.session.id,
            codex,
            "worker",
            "worker-1",
            AgentCli::Codex,
            None,
        );
        mux.manifests.insert(codex, mf);
        let unknown = push_cat_panel(&mut mux, "worker", PanelState::Working);

        for (id, hook, opens) in [
            (claude, own, true),
            (claude, None, false),
            (codex, None, false),
            (codex, own, false),
            (unknown, own, false),
        ] {
            mux.panels.iter_mut().find(|p| p.id == id).unwrap().state = PanelState::Idle;
            mux.ingest_signal(env_submit(&mux, id, hook, "p1"), None, None);
            let state = if opens {
                PanelState::Working
            } else {
                PanelState::Idle
            };
            assert_eq!(state_of(&mux, id), state, "{hook:?}");
            mux.ingest_signal(env_stop_main(&mux, id, hook), None, None);
            assert_eq!(state_of(&mux, id), PanelState::Idle, "{hook:?}");
        }
        mux.shutdown();
    }

    /// A Stop that reaches caucus without the panel's env reports the sends
    /// its transcript shows taken, as a bound one does: the send it took is
    /// done, and the one still owed keeps the turn open.
    #[tokio::test]
    async fn an_unbound_stop_takes_the_sends_it_reports() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-known");
        let (own, _) = claudes();
        mux.ingest_signal(env_submit(&mux, id, own, "p1"), None, None);
        use crate::session::id::SendId;
        let (taken, queued) = (SendId::new(), SendId::new());
        for send in [taken, queued] {
            mux.sends.paste(
                id,
                send,
                crate::session::runtime::input::Submission::Work,
                0,
            );
        }
        mux.sends.enter(id, &[taken, queued]);

        let mut stop = unbound_stop("conv-known", None);
        stop.sends_taken = vec![taken];
        mux.handle_unbound_signal(stop, None, None);
        assert_eq!(mux.sends.entered(id), [queued]);
        assert_eq!(
            state_of(&mux, id),
            PanelState::Working,
            "the queued send's turn"
        );

        let mut stop = unbound_stop("conv-known", None);
        stop.sends_taken = vec![queued];
        mux.handle_unbound_signal(stop, None, None);
        assert!(mux.sends.entered(id).is_empty());
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A round a hooked main's Stop hook delivers continues its turn, which
    /// its next Stop ends: the delivery counts nothing.
    #[tokio::test]
    async fn a_hook_delivery_on_hooks_ends_at_the_next_stop() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = panel_with_known_id(&mut mux, "conv-main");
        mux.main_panel_id = Some(main);
        let (own, _) = claudes();
        mux.ingest_signal(env_submit(&mux, main, own, "p1"), None, None);
        mux.enqueue_question_notice(PanelId::new(), "reviewer".into(), "which API?".into());

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        mux.ingest_signal(env_stop_main(&mux, main, own), Some(tx), None);
        assert!(rx.try_recv().is_ok(), "the notice rides the Stop");
        assert_eq!(state_of(&mux, main), PanelState::Working);

        mux.ingest_signal(env_stop_main(&mux, main, own), None, None);
        assert_eq!(state_of(&mux, main), PanelState::Idle);
        mux.shutdown();
    }

    /// `claude -p /clear` run inside a panel starts a conversation from its
    /// own pid, which moves nothing. The panel's own `/clear` moves it to the
    /// new conversation as its `SessionStart` arrives, with no `SessionEnd`
    /// before it and no transcript to read. The hook closes no turn: claude
    /// submitted none for the `/clear`.
    #[tokio::test]
    async fn only_the_panels_own_clear_moves_its_conversation() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let (own, nested) = claudes();

        mux.ingest_signal(env_clear(&mux, id, nested, "conv-n"), None, None);
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-a"));
        assert_eq!(state_of(&mux, id), PanelState::Working);

        mux.ingest_signal(env_clear(&mux, id, own, "conv-b"), None, None);
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
        assert_eq!(mux.manifests[&id].resumable_session_id(), None);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.shutdown();
    }

    /// The panel's own `SessionStart` moves it only to a conversation
    /// `/clear` began or a resume continued, or to its first when it has none
    /// recorded; a start of the one it runs, or a compaction's, leaves it.
    #[tokio::test]
    async fn only_an_own_clear_or_resume_moves_a_recorded_conversation() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let (own, _) = claudes();
        let conversation =
            |mux: &Multiplexer| mux.manifests[&id].claude_session_id().map(str::to_string);

        for source in ["startup", "compact"] {
            mux.ingest_signal(env_start(&mux, id, own, source, "conv-x"), None, None);
            assert_eq!(conversation(&mux).as_deref(), Some("conv-a"), "{source}");
        }
        mux.ingest_signal(env_start(&mux, id, own, "resume", "conv-r"), None, None);
        assert_eq!(conversation(&mux).as_deref(), Some("conv-r"));
        assert_eq!(mux.manifests[&id].resumable_session_id(), Some("conv-r"));
        mux.ingest_signal(env_start(&mux, id, own, "clear", "conv-b"), None, None);
        assert_eq!(conversation(&mux).as_deref(), Some("conv-b"));

        mux.manifests.get_mut(&id).unwrap().claude_session_id = None;
        mux.ingest_signal(env_start(&mux, id, own, "startup", "conv-s"), None, None);
        assert_eq!(conversation(&mux).as_deref(), Some("conv-s"));
        mux.shutdown();
    }

    /// A hook that cannot tell whose it is (no claude named, or its birth
    /// unread): its Stop settles the panel, and no `SessionStart` of it
    /// moves the conversation.
    #[tokio::test]
    async fn a_hook_that_cannot_tell_settles_its_turn_and_moves_nothing() {
        for claude in [
            None,
            Some(HookClaude {
                pid: 300,
                started_by: None,
            }),
        ] {
            let tmp = TempDir::new().unwrap();
            let mut mux = mux(&tmp);
            let id = panel_with_known_id(&mut mux, "conv-a");
            for (source, sid) in [
                ("startup", "conv-n"),
                ("resume", "conv-r"),
                ("clear", "conv-c"),
            ] {
                mux.ingest_signal(env_start(&mux, id, claude, source, sid), None, None);
                assert_eq!(
                    mux.manifests[&id].claude_session_id(),
                    Some("conv-a"),
                    "{claude:?} {source}"
                );
            }
            let payload = serde_json::json!({ "session_id": "conv-a" });
            mux.ingest_signal(env_stop(&mux, id, claude, payload), None, None);
            assert_eq!(state_of(&mux, id), PanelState::Idle, "{claude:?}");
            mux.shutdown();
        }
    }

    /// An unbound hook is its panel's own only by the exact conversation id
    /// the panel's manifest holds: its Stop settles the panel and its submit
    /// counts. A transcript naming the panel's conversation as its parent —
    /// a fork's, or one `/clear` started — proves nothing: neither its Stop
    /// nor its submit counts, and the panel keeps its conversation.
    #[tokio::test]
    async fn an_unbound_hook_counts_only_by_its_exact_conversation() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let child = tmp.path().join("child.jsonl");
        std::fs::write(
            &child,
            concat!(
                "{\"type\":\"derived-from\",\"sessionId\":\"conv-b\",\"sessions\":",
                "[{\"id\":\"conv-a\",\"via\":\"clear\"}]}\n",
                "{\"type\":\"assistant\",\"session_id\":\"conv-a\",\"message\":{}}\n",
            ),
        )
        .unwrap();
        let submit = |sid: &str| {
            SignalEvent::Unbound(UnboundSignal::now(
                UnboundKind::PromptSubmit {
                    prompt_id: Some(format!("{sid}-p1")),
                    sends: Vec::new(),
                },
                None,
                serde_json::json!({
                    "session_id": sid,
                    "transcript_path": child.display().to_string(),
                }),
            ))
        };
        let stop = |sid: &str| SignalEvent::Unbound(unbound_stop(sid, Some(&child)));

        mux.ingest_signal(stop("conv-b"), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Working, "a child's Stop");
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-a"));
        mux.ingest_signal(stop("conv-a"), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle, "its own Stop");

        mux.ingest_signal(submit("conv-b"), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle, "a child's submit");
        mux.ingest_signal(submit("conv-a"), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Working, "its own submit");
        mux.shutdown();
    }

    /// A codex panel is in Screen mode: no Stop ends its turn, a Claude
    /// hook's under its env nor codex's own notify.
    #[tokio::test]
    async fn no_stop_ends_a_codex_panels_turn() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = push_cat_panel(&mut mux, "worker", PanelState::Working);
        let mf = AgentManifest::new(
            mux.session.id,
            id,
            "worker",
            "worker-1",
            AgentCli::Codex,
            None,
        );
        mux.manifests.insert(id, mf);

        let (own, _) = claudes();
        let payload = serde_json::json!({ "session_id": "conv-nested" });
        mux.ingest_signal(env_stop(&mux, id, own, payload), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Working);

        let notify = serde_json::json!({ "type": "agent-turn-complete", "thread-id": "t-1" });
        mux.ingest_signal(env_stop(&mux, id, None, notify), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.shutdown();
    }

    /// A codex notify ends no turn, but what it says is the turn's report:
    /// its last message is what a watch on the panel reads.
    #[tokio::test]
    async fn a_codex_notify_records_its_last_message() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = push_cat_panel(&mut mux, "worker", PanelState::Working);
        let mf = AgentManifest::new(
            mux.session.id,
            id,
            "worker",
            "worker-1",
            AgentCli::Codex,
            None,
        );
        mux.manifests.insert(id, mf);

        let notify = serde_json::json!({ "type": "agent-turn-complete" });
        let mut stop = env_stop(&mux, id, None, notify);
        if let SignalEvent::Turn(s) = &mut stop {
            s.last_message = Some("3 findings".into());
        }
        mux.ingest_signal(stop, None, None);

        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert_eq!(mux.manifests[&id].last_message(), Some("3 findings"));
        mux.shutdown();
    }

    /// A Stop records only what it proves. On a Screen-mode panel it ends no
    /// turn: the manifest keeps its state and gains no `TurnCompleted`. A
    /// Stop that cannot prove it is the panel's own claude's, which may be a
    /// claude the agent started, moves no conversation, on either mode.
    #[tokio::test]
    async fn a_stop_records_only_what_it_proves() {
        use crate::agent::manifest::record_prompt_delivered;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let codex = push_cat_panel(&mut mux, "worker", PanelState::Working);
        let mut mf = AgentManifest::new(
            mux.session.id,
            codex,
            "worker",
            "worker-1",
            AgentCli::Codex,
            None,
        );
        record_prompt_delivered(&mut mf, &mux.session.root_dir).unwrap();
        mux.manifests.insert(codex, mf);
        let claude = panel_with_known_id(&mut mux, "conv-own");
        let nested = serde_json::json!({ "session_id": "conv-nested" });

        let mark = mux.manifests[&codex].mark();
        mux.ingest_signal(env_stop(&mux, codex, None, nested.clone()), None, None);
        let mf = &mux.manifests[&codex];
        assert_eq!(state_of(&mux, codex), PanelState::Working);
        assert_eq!(mf.derived_state(), DerivedState::Working);
        assert!(!mf.turn_ended_since(mark), "no TurnCompleted");
        assert_eq!(mf.claude_session_id(), None);

        mux.ingest_signal(env_stop(&mux, claude, None, nested), None, None);
        assert_eq!(state_of(&mux, claude), PanelState::Idle, "it counts");
        assert_eq!(mux.manifests[&claude].claude_session_id(), Some("conv-own"));
        mux.shutdown();
    }

    /// Without proof, a Stop's message counts unless its transcript names a
    /// claude that launched it: after a `/clear` caucus cannot trace, the
    /// panel's own messages still count on either mode, and on a sub-host,
    /// whose transcript main cannot read, every message counts. Its
    /// conversation moves only when proven.
    #[tokio::test]
    async fn an_unproven_stop_counts_unless_a_claude_launched_it() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let hook = panel_with_known_id(&mut mux, "conv-own");
        let screen = panel_with_known_id(&mut mux, "conv-own");
        mux.manifests.get_mut(&screen).unwrap().screen_mode = true;
        let remote = panel_with_known_id(&mut mux, "conv-own");
        cut_feed(&mut mux, remote, &tmp);
        let launched = tmp.path().join("launched.jsonl");
        let derived = serde_json::json!({
            "type": "derived-from", "v": 1, "sessionId": "conv-n", "sessions": [
                { "type": "claude_code_session", "id": "conv-x", "via": "subprocess" },
            ],
        });
        std::fs::write(&launched, format!("{derived}\n")).unwrap();
        let untraced = tmp.path().join("untraced.jsonl");
        std::fs::write(&untraced, "{\"type\":\"user\"}\n").unwrap();
        let stop = |mux: &Multiplexer, panel: PanelId, sid: &str, transcript: &std::path::Path| {
            let transcript = transcript.display().to_string();
            let payload = serde_json::json!({ "session_id": sid, "transcript_path": transcript });
            let mut stop = env_stop(mux, panel, None, payload);
            if let SignalEvent::Turn(s) = &mut stop {
                s.last_message = Some(format!("{sid} answer"));
            }
            stop
        };
        let since = |mux: &Multiplexer, panel: PanelId, mark| {
            mux.manifests[&panel]
                .last_message_since(mark)
                .map(str::to_owned)
        };

        for panel in [hook, screen] {
            let mark = mux.manifests[&panel].mark();
            mux.ingest_signal(stop(&mux, panel, "conv-n", &launched), None, None);
            assert_eq!(state_of(&mux, panel), PanelState::Working, "dropped");
            assert_eq!(since(&mux, panel, mark), None);
            mux.ingest_signal(stop(&mux, panel, "conv-b", &untraced), None, None);
            assert_eq!(since(&mux, panel, mark).as_deref(), Some("conv-b answer"));
            let mf = &mux.manifests[&panel];
            assert_eq!(mf.transcript_path(), Some(untraced.as_path()));
            assert_eq!(mf.claude_session_id(), Some("conv-own"));
        }
        assert_eq!(state_of(&mux, hook), PanelState::Idle);

        let mark = mux.manifests[&remote].mark();
        mux.ingest_signal(stop(&mux, remote, "conv-n", &launched), None, Some("box"));
        assert_eq!(since(&mux, remote, mark).as_deref(), Some("conv-n answer"));
        assert_eq!(mux.manifests[&remote].claude_session_id(), Some("conv-own"));
        mux.shutdown();
    }

    /// An unproven Stop of the panel's own conversation needs no lineage:
    /// its transcript is not read, here one that does not exist.
    #[tokio::test]
    async fn an_unproven_stop_of_the_current_conversation_reads_no_transcript() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = panel_with_known_id(&mut mux, "conv-a");
        let missing = tmp.path().join("missing.jsonl");
        let payload = serde_json::json!({
            "session_id": "conv-a", "transcript_path": missing.display().to_string(),
        });
        let SignalEvent::Turn(stop) = env_stop(&mux, panel, None, payload) else {
            unreachable!()
        };
        assert_eq!(mux.turn_claim(&stop), TurnClaim::Panel { moves: true });
        mux.shutdown();
    }

    /// An unproven Stop moves the panel's conversation only to one its
    /// transcript proves a successor of it: carried on by a `/clear`. A
    /// nested `claude -p` names its launcher, and is no successor even when
    /// it carries that launcher's `clear` lineage, nor is a conversation
    /// with no lineage at all.
    #[tokio::test]
    async fn an_unproven_stop_moves_only_to_a_proven_successor() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = panel_with_known_id(&mut mux, "conv-a");
        let transcript = |name: &str, sessions: serde_json::Value| {
            let path = tmp.path().join(name);
            let derived = serde_json::json!({
                "type": "derived-from", "v": 1, "sessionId": name, "sessions": sessions,
            });
            let user = serde_json::json!({ "type": "user", "sessionId": name });
            std::fs::write(&path, format!("{derived}\n{user}\n")).unwrap();
            path
        };
        let session = |id: &str, via: &str| serde_json::json!({ "type": "claude_code_session", "id": id, "via": via });
        let nested = transcript(
            "conv-n",
            serde_json::json!([session("conv-x", "subprocess"), session("conv-a", "clear")]),
        );
        let fresh = transcript("conv-f", serde_json::json!([]));
        let cleared = transcript("conv-b", serde_json::json!([session("conv-a", "clear")]));
        let stop = |mux: &Multiplexer, sid: &str, path: &std::path::Path| {
            let payload = serde_json::json!({
                "session_id": sid, "transcript_path": path.display().to_string(),
            });
            env_stop(mux, panel, None, payload)
        };

        for (sid, path) in [("conv-n", &nested), ("conv-f", &fresh)] {
            mux.ingest_signal(stop(&mux, sid, path), None, None);
            assert_eq!(
                mux.manifests[&panel].claude_session_id(),
                Some("conv-a"),
                "{sid}"
            );
        }
        mux.ingest_signal(stop(&mux, "conv-b", &cleared), None, None);
        assert_eq!(mux.manifests[&panel].claude_session_id(), Some("conv-b"));
        mux.shutdown();
    }

    /// A claude whose birth environment caucus cannot read is in Screen mode
    /// for life: caucus reads its own child's at spawn, which on this machine
    /// it can while the child lives.
    #[tokio::test]
    async fn a_claude_whose_birth_env_is_unread_is_in_screen_mode() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = panel_with_known_id(&mut mux, "conv-a");
        assert!(mux.hook_mode(panel));
        mux.manifests.get_mut(&panel).unwrap().screen_mode = true;
        assert!(!mux.hook_mode(panel));

        let mut pty =
            crate::pty::Pty::spawn(&crate::pty::PtyCommand::new("/bin/cat"), 80, 24).unwrap();
        assert!(pty.birth_env_readable());
        pty.kill().unwrap();
        assert!(!pty.birth_env_readable(), "a reaped child has none to read");
        mux.shutdown();
    }

    /// A panel whose claude runs under a wrapper that does not exec it: its
    /// hooks, read as a hook reads them, settle the panel, and those of a
    /// claude it started do not, however the panel launched it.
    #[tokio::test]
    async fn a_claude_under_a_wrapper_is_its_panels_own() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let dir = tmp.path();
        let script = |name: &str, body: String| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let own_pid = dir.join("own.pid");
        let nested_pid = dir.join("nested.pid");
        let claude = script(
            "claude",
            format!(
                "echo $$ > '{own}'\n\
                 CLAUDE_PID=$$ sh -c 'echo $$ > \"$0\"; exec sleep 600' '{nested}' &\n\
                 wait\n",
                own = own_pid.display(),
                nested = nested_pid.display(),
            ),
        );
        let wrapper = script(
            "wrapper",
            format!("'{}' \"$@\"\nexit $?\n", claude.display()),
        );
        let mut cmd = crate::pty::PtyCommand::new("/bin/sh");
        cmd.args = vec![wrapper.into_os_string()];
        let mut panel = crate::bench_support::cat_panel("worker");
        panel.pty = crate::pty::Pty::spawn(&cmd, 78, 22).unwrap();
        panel.state = PanelState::Working;
        let id = panel.id;
        mux.panels.push(panel);
        let mf = AgentManifest::new(
            mux.session.id,
            id,
            "worker",
            "worker-1",
            AgentCli::Claude,
            None,
        );
        mux.manifests.insert(id, mf);
        let pid_in = |path: &std::path::Path| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(pid) = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok())
                {
                    return pid;
                }
                assert!(std::time::Instant::now() < deadline, "{path:?}");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let own = crate::signal::post::claude_of(pid_in(&own_pid));
        let nested = crate::signal::post::claude_of(pid_in(&nested_pid));
        assert_eq!(nested.started_by, Some(StartedBy::Claude(own.pid)));

        let payload = serde_json::json!({ "session_id": "conv-nested" });
        mux.ingest_signal(env_stop(&mux, id, Some(nested), payload), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        let payload = serde_json::json!({ "session_id": "conv-own" });
        mux.ingest_signal(env_stop(&mux, id, Some(own), payload), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }
}
