//! Unbound turn-signal resolution (`docs/design.md` §7.8).
//!
//! The exact signal path names its panel via the `CAUCUS_*` env caucus injects
//! at spawn — inherited process state. Claude Code can move a live
//! conversation into a process that inherited nothing from the panel's PTY:
//! the `claude daemon` re-hosts sessions across auto-update restarts and crash
//! recovery (`--fork-session`, with a *fresh* conversation id). The hook still
//! fires there, posts an [`UnboundSignal`] to every live caucus socket
//! (`caucus signal post --discover`), and this module is the server half: the
//! single owner of the unbound→bound conversion. It decides — from the payload
//! alone — whether the conversation is one of this session's panels, then
//! routes the bound signal through the ordinary turn-completion owner
//! ([`Multiplexer::handle_signal_with_reply`]), which also heals the
//! manifest's stored conversation id (`record_turn_completed` lifts the
//! payload's `session_id`), so a fork's very next signal matches by exact id.
//!
//! Resolution rules, in order:
//! 1. **Exact**: the payload's conversation id is one this session's manifests
//!    already hold — the same process lost only its env, not its identity.
//! 2. **Lineage**: the id is unknown (a fork minted it), but the conversation
//!    transcript's head carries the records copied from its parent, and those
//!    records name the parent's conversation id — if exactly one panel's known
//!    id appears there, the fork is that panel's conversation continued.
//! 3. Otherwise the signal is not ours: the reply sender is dropped (the
//!    server answers allow) and nothing changes.
//!
//! A signal that came through a sub-host's link is matched against that
//! host's panels by rule 1 alone: its transcript and cwd name that host's
//! filesystem, which main cannot read.
//!
//! A conversation judged not-ours after a complete lineage read is cached
//! (`Multiplexer::unbound_unclaimed`) so ordinary env-less Claude sessions on
//! the machine do not cost a transcript read per turn. A panel spawned later
//! is matched by rule 1 before the cache is consulted, so the cache can never
//! shadow a real panel.

use std::collections::HashSet;
use std::path::Path;

use tracing::{debug, warn};

use super::*;
use crate::role::spec::AgentCli;
use crate::signal::{
    HookClaude, LifecycleKind, LifecycleSignal, StartedBy, StopDirective, TurnSignal, UnboundSignal,
};

/// How much of a transcript's head a lineage scan reads. A fork's transcript
/// begins with bookkeeping records (file-history snapshots can run to hundreds
/// of KiB per line) before the copied parent records that carry the parent's
/// conversation id; the observed distance is well under 1 MiB, and 4 MiB of
/// headroom keeps one bounded read cheap while making a false "no lineage"
/// unlikely. A capped read that found nothing is *not* cached as not-ours —
/// the next signal simply re-reads — so the cap bounds cost, never
/// correctness.
const TRANSCRIPT_HEAD_CAP: usize = 4 * 1024 * 1024;

/// Which resolution rule claimed an unbound signal for a panel
/// (`resolve_unbound_panel`).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum UnboundMatch {
    /// Rule 1 — the payload's conversation id is one caucus already holds.
    /// Proof of identity: the same conversation, only its env was lost.
    Exact,
    /// Rule 2 — the id is unknown, but the transcript head names exactly one
    /// panel's known conversation id. This is *inference*, not proof: it reads
    /// a fork as its parent's conversation continued, and every conversation
    /// forked from the same ancestor carries that ancestor's id in its head.
    Lineage,
}

/// The conversation a Claude hook payload names (`session_id`). `None` for a
/// payload naming none — codex's notify JSON.
pub(super) fn payload_conversation(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get("session_id")
        .and_then(serde_json::Value::as_str)
}

/// Whose a hook signal posted under a panel's env is
/// ([`Multiplexer::signal_owner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalOwner {
    /// The own claude of a panel known to run claude: born from no claude.
    Panel,
    /// A claude the panel's agent started: dropped.
    Nested,
    /// The hook could not tell, or the panel's agent is not known: its turn
    /// signals count for the panel, but its submits are dropped and its
    /// `SessionStart` moves no conversation.
    Unproven,
}

impl Multiplexer {
    /// Whose a signal from `claude` is, posted under `panel`'s env. That env
    /// names the panel, but every process the agent starts inherits it, so a
    /// `claude` the agent runs posts under the panel too. Such a claude was
    /// started from another, which a panel's own never is, and a claude in a
    /// panel whose agent is not one is never its own (`docs/design.md` §7.10).
    fn signal_owner(&self, panel: PanelId, claude: Option<HookClaude>) -> SignalOwner {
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

    /// Ingest a turn signal posted with the `CAUCUS_*` env: another claude's
    /// is dropped, and its hook allowed; any other settles the panel.
    pub(super) fn handle_bound_signal(
        &mut self,
        sig: TurnSignal,
        reply: Option<tokio::sync::oneshot::Sender<StopDirective>>,
    ) {
        if self.signal_owner(sig.panel_id, sig.claude) != SignalOwner::Nested {
            return self.handle_signal_with_reply(sig, reply);
        }
        debug!(
            panel = %sig.panel_id,
            claude = ?sig.claude,
            "turn signal of a claude the panel runs; dropped"
        );
    }

    /// Ingest a lifecycle signal, under the same rule as
    /// [`Self::handle_bound_signal`]. Only the panel's own claude, proven,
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

    /// Ingest an [`UnboundSignal`]: resolve which panel (if any) it belongs to
    /// and hand the bound signal to the ordinary turn-completion owner. A
    /// signal that resolves to no panel drops `reply`, which the server
    /// answers as allow — the posting hook proceeds untouched.
    ///
    /// The reply slot is passed through only for the **main** panel, mirroring
    /// the exact path where `CAUCUS_HOOK_REPLY=1` is injected into the main
    /// panel alone; every gate `handle_signal_with_reply` applies (compose
    /// hold, alternation) applies here unchanged.
    ///
    /// `source` is the sub-host the signal came through (`None`: this
    /// machine); only panels running there can claim it.
    pub fn handle_unbound_signal(
        &mut self,
        sig: UnboundSignal,
        reply: Option<tokio::sync::oneshot::Sender<StopDirective>>,
        source: Option<&str>,
    ) {
        let Some((panel_id, matched_by)) = self.resolve_unbound_panel(&sig, source) else {
            return;
        };
        if matched_by == UnboundMatch::Lineage {
            self.log_lineage_claim(panel_id, &sig);
        }
        let wants_reply = Some(panel_id) == self.main_panel_id;
        let bound = TurnSignal {
            session_id: self.session.id,
            panel_id,
            ts: sig.ts,
            kind: sig.kind,
            last_message: sig.last_message,
            transcript_path: sig.transcript_path,
            wants_reply,
            claude: None,
            sends_taken: sig.sends_taken,
            fired_ns: sig.fired_ns,
            entered: match source {
                None => self.entered_here(panel_id, sig.fired_ns),
                Some(_) => sig.entered,
            },
            raw_hook_payload: sig.raw_hook_payload,
        };
        self.handle_signal_with_reply(bound, if wants_reply { reply } else { None });
    }

    /// Resolve an unbound signal to this session's panel, or `None` when the
    /// conversation is not (provably) ours. See the module docs for the rule
    /// order; this is the only place an unbound signal acquires a panel id.
    /// Record that a lineage claim — the *inferred* rule — bound a signal to a
    /// panel, with the state that decides whether the inference was safe.
    ///
    /// A lineage claim routes straight into `handle_signal_with_reply`, which
    /// ends the panel's turn and settles its round unconditionally. When the
    /// claimed panel was **working**, the claim just reported a turn ending on
    /// a panel caucus believed was mid-turn: either the fork really is that
    /// panel's conversation moved (correct), or a *different* conversation
    /// forked from the same ancestor just settled a live panel's round early.
    /// Nothing in the payload separates those two, so the claim is logged with
    /// the evidence rather than gated on a guess — see the open question in
    /// `docs/design.md` §7.8.
    fn log_lineage_claim(&self, panel_id: PanelId, sig: &UnboundSignal) {
        let state = self
            .panels
            .iter()
            .find(|p| p.id == panel_id)
            .map(|p| p.state());
        let known_id = self
            .manifests
            .get(&panel_id)
            .and_then(|m| m.claude_session_id().map(str::to_string));
        warn!(
            panel = %panel_id,
            claude_session_id = ?sig.claude_session_id,
            matched_panel_conversation = ?known_id,
            transcript = ?sig.transcript_path,
            panel_state = ?state,
            kind = ?sig.kind,
            "unbound signal claimed by lineage inference, not exact id"
        );
    }

    fn resolve_unbound_panel(
        &mut self,
        sig: &UnboundSignal,
        source: Option<&str>,
    ) -> Option<(PanelId, UnboundMatch)> {
        // Without a conversation id there is nothing to match on — and
        // nothing to key a cache entry by.
        let sid = sig.claude_session_id.as_deref()?;

        // Rule 1 — exact. Checked before the not-ours cache so a panel that
        // *becomes* known (spawned or healed after a cache entry landed) can
        // never be shadowed by it.
        if let Some(id) = self.panel_by_claude_session_id(sid, source) {
            return Some((id, UnboundMatch::Exact));
        }
        // A sub-host's transcript and cwd are not on this machine.
        if source.is_some() {
            return None;
        }

        if self.unbound_unclaimed.contains(sid) {
            return None;
        }

        // Cost bound, not a correctness gate: a conversation running outside
        // this session's repo (and outside every panel worktree) cannot be a
        // fork of one of its panels, so its transcript is never read. A
        // payload without `cwd` skips the gate — lineage still decides.
        if let Some(cwd) = sig.cwd.as_deref()
            && !self.unbound_cwd_plausible(cwd)
        {
            self.unbound_unclaimed.insert(sid.to_string());
            return None;
        }

        // Rule 2 — lineage. A missing transcript path or an unreadable file
        // is not cached: both can be transient, and the read costs nothing
        // when it fails.
        let transcript = sig.transcript_path.as_deref()?;
        let (head_ids, complete) = transcript_head_session_ids(transcript)?;
        let matches: Vec<PanelId> = self
            .manifests
            .iter()
            .filter(|(_, m)| m.claude_session_id().is_some_and(|k| head_ids.contains(k)))
            .map(|(&id, _)| id)
            .filter(|&id| self.panel_runs_on(id, None))
            .collect();
        match matches.as_slice() {
            [id] => Some((*id, UnboundMatch::Lineage)),
            [] => {
                // Only a complete read proves the head names no panel of
                // ours; a capped read may simply not have reached the copied
                // parent records yet.
                if complete {
                    self.unbound_unclaimed.insert(sid.to_string());
                }
                None
            }
            many => {
                // Two panels' conversations named by one head cannot be
                // disambiguated; claiming either could settle the wrong
                // panel. Left uncached so the anomaly stays observable.
                warn!(
                    claude_session_id = %sid,
                    candidates = many.len(),
                    "unbound signal lineage is ambiguous; leaving it unclaimed"
                );
                None
            }
        }
    }

    /// The panel on `host` whose manifest holds `sid` as its Claude
    /// conversation id.
    fn panel_by_claude_session_id(&self, sid: &str, host: Option<&str>) -> Option<PanelId> {
        self.manifests
            .iter()
            .find(|&(&id, m)| m.claude_session_id() == Some(sid) && self.panel_runs_on(id, host))
            .map(|(&id, _)| id)
    }

    /// Whether `cwd` could belong to one of this machine's panels: inside the
    /// session repo, or inside any of their worktrees (worktrees live
    /// *outside* the repo checkout). A sub-host panel's worktree path names a
    /// directory on that host.
    fn unbound_cwd_plausible(&self, cwd: &Path) -> bool {
        cwd.starts_with(&self.session.repo_path)
            || self
                .manifests
                .iter()
                .filter(|&(&id, _)| self.panel_runs_on(id, None))
                .filter_map(|(_, m)| m.worktree_path.as_deref())
                .any(|wt| cwd.starts_with(wt))
    }
}

/// Collect every Claude conversation id named at the top level of the first
/// [`TRANSCRIPT_HEAD_CAP`] bytes of the transcript JSONL at `path`, plus
/// whether the whole file was read (`true`) or the read was capped.
///
/// A fork's transcript carries the records copied from its parent
/// conversation, and each record names its own conversation id as a top-level
/// field — `sessionId` on Claude Code's newer record shapes, `session_id` on
/// older ones, so both spellings are collected. A conversation `/clear` started
/// copies nothing; its `derived-from` record names the one it continues
/// ([`continued_conversations`]). Otherwise only top-level fields count:
/// a conversation id merely *mentioned* in message text sits nested under the
/// record's message content and must not create lineage (the main worker's
/// conversation routinely quotes its sub-agents' ids).
///
/// Returns `None` when the file cannot be read at all. A partial trailing
/// line (the cap landed mid-line, or a writer is mid-append) is skipped, as is
/// any line that is not a JSON object.
fn transcript_head_session_ids(path: &Path) -> Option<(HashSet<String>, bool)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; TRANSCRIPT_HEAD_CAP];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    buf.truncate(filled);
    let complete = filled < TRANSCRIPT_HEAD_CAP;

    let mut ids = HashSet::new();
    let mut lines = buf.split(|&b| b == b'\n').peekable();
    while let Some(line) = lines.next() {
        // The final fragment has no terminating newline: on a capped read it
        // is mid-line for certain; on a complete read it may be a writer's
        // half-appended record. Skip it either way — the ids it could carry
        // arrive with a later signal's read.
        if lines.peek().is_none() {
            break;
        }
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        for key in ["sessionId", "session_id"] {
            if let Some(sid) = record.get(key).and_then(serde_json::Value::as_str) {
                ids.insert(sid.to_string());
            }
        }
        ids.extend(continued_conversations(&record));
    }
    Some((ids, complete))
}

/// The conversations a transcript's `derived-from` record says this one
/// continues. `clear` and `compact` carry the same agent on; `subprocess` is a
/// nested `claude` the agent ran — another agent, whose record names the
/// panel's conversation all the same — so it, and any `via` not known to be a
/// continuation, does not count.
fn continued_conversations(record: &serde_json::Value) -> Vec<String> {
    if record.get("type").and_then(serde_json::Value::as_str) != Some("derived-from") {
        return Vec::new();
    }
    record
        .get("sessions")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| {
            matches!(
                s.get("via").and_then(serde_json::Value::as_str),
                Some("clear" | "compact")
            )
        })
        .filter_map(|s| s.get("id").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect()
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

    /// An unbound Stop whose payload names `sid`, `transcript`, and `cwd` —
    /// what `caucus signal post --discover` builds from a real hook payload.
    fn unbound_stop(sid: &str, transcript: Option<&Path>, cwd: &Path) -> UnboundSignal {
        let mut payload = serde_json::json!({
            "session_id": sid,
            "cwd": cwd.display().to_string(),
        });
        if let Some(t) = transcript {
            payload["transcript_path"] = serde_json::json!(t.display().to_string());
        }
        UnboundSignal::now(TurnKind::Stop, Some("done".into()), payload)
    }

    /// Rule 1: the daemon re-hosted the same conversation (env lost, id kept).
    /// The unbound Stop settles the panel exactly as the env path would.
    #[tokio::test]
    async fn unbound_with_a_known_conversation_id_settles_the_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-known");
        let cwd = mux.session.repo_path.clone();

        mux.handle_unbound_signal(unbound_stop("conv-known", None, &cwd), None, None);

        assert_eq!(
            mux.panels.iter().find(|p| p.id == id).unwrap().state(),
            PanelState::Idle,
            "an exact-id unbound Stop must settle the panel"
        );
        assert_eq!(mux.manifests[&id].derived_state(), DerivedState::Idle);
        mux.shutdown();
    }

    /// Rule 2 plus the heal: a fork minted a fresh conversation id, but its
    /// transcript head carries records copied from the parent conversation.
    /// The panel settles AND the manifest learns the fork's id, so the next
    /// signal matches by exact id (and `caucus resume` resumes the fork, not
    /// the stale parent).
    #[tokio::test]
    async fn unbound_fork_resolves_by_lineage_and_heals_the_stored_id() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-parent");
        let cwd = mux.session.repo_path.clone();

        let transcript = tmp.path().join("fork.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                "{\"type\":\"ai-title\",\"sessionId\":\"conv-fork\"}\n",
                "{\"type\":\"assistant\",\"session_id\":\"conv-parent\",\"message\":{}}\n",
            ),
        )
        .unwrap();

        mux.handle_unbound_signal(
            unbound_stop("conv-fork", Some(&transcript), &cwd),
            None,
            None,
        );

        assert_eq!(
            mux.panels.iter().find(|p| p.id == id).unwrap().state(),
            PanelState::Idle,
            "a lineage-resolved unbound Stop must settle the panel"
        );
        assert_eq!(
            mux.manifests[&id].claude_session_id(),
            Some("conv-fork"),
            "the manifest heals to the fork's conversation id"
        );
        mux.shutdown();
    }

    /// The two claiming rules must stay distinguishable, because only one of
    /// them is *proof*: an exact id is the same conversation, a lineage match
    /// is an inference from a shared ancestor. The distinction is what
    /// `handle_unbound_signal` logs on, so a claim that settles a live panel
    /// can be traced back to which rule made it.
    #[tokio::test]
    async fn unbound_reports_which_rule_claimed_the_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-parent");
        let cwd = mux.session.repo_path.clone();

        assert_eq!(
            mux.resolve_unbound_panel(&unbound_stop("conv-parent", None, &cwd), None),
            Some((id, UnboundMatch::Exact)),
            "a known conversation id is proof, not inference"
        );

        let transcript = tmp.path().join("fork.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\":\"assistant\",\"session_id\":\"conv-parent\",\"message\":{}}\n",
        )
        .unwrap();
        assert_eq!(
            mux.resolve_unbound_panel(&unbound_stop("conv-fork", Some(&transcript), &cwd), None),
            Some((id, UnboundMatch::Lineage)),
            "an unknown id matched through the transcript head is inference"
        );
        mux.shutdown();
    }

    /// A conversation running outside the repo (and every worktree) is not
    /// ours: nothing changes, and its transcript is never read — the cwd gate
    /// caches the verdict without IO.
    #[tokio::test]
    async fn unbound_from_a_foreign_cwd_is_unclaimed_without_a_transcript_read() {
        let tmp = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-parent");

        // The transcript WOULD establish lineage — the cwd gate must reject
        // before it is consulted.
        let transcript = elsewhere.path().join("t.jsonl");
        std::fs::write(&transcript, "{\"session_id\":\"conv-parent\"}\n{}\n").unwrap();

        mux.handle_unbound_signal(
            unbound_stop("conv-foreign", Some(&transcript), elsewhere.path()),
            None,
            None,
        );

        assert_eq!(
            mux.panels.iter().find(|p| p.id == id).unwrap().state(),
            PanelState::Working,
            "a foreign-cwd signal must not touch any panel"
        );
        assert!(
            mux.unbound_unclaimed.contains("conv-foreign"),
            "the foreign conversation is cached as not-ours"
        );
        mux.shutdown();
    }

    /// The not-ours cache short-circuits: once a conversation is judged
    /// not-ours after a complete read, a later signal is not re-judged — even
    /// if its transcript would now match.
    #[tokio::test]
    async fn unbound_unclaimed_verdict_is_cached_after_a_complete_read() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-parent");
        let cwd = mux.session.repo_path.clone();

        // First signal: transcript names no known conversation → not ours,
        // cached (the file was read to EOF).
        let transcript = tmp.path().join("t.jsonl");
        std::fs::write(&transcript, "{\"sessionId\":\"conv-stranger\"}\n{}\n").unwrap();
        mux.handle_unbound_signal(
            unbound_stop("conv-stranger", Some(&transcript), &cwd),
            None,
            None,
        );
        assert!(mux.unbound_unclaimed.contains("conv-stranger"));

        // Rewrite the transcript so lineage WOULD match now: the cache must
        // still answer, proving no re-read happens.
        std::fs::write(&transcript, "{\"session_id\":\"conv-parent\"}\n{}\n").unwrap();
        mux.handle_unbound_signal(
            unbound_stop("conv-stranger", Some(&transcript), &cwd),
            None,
            None,
        );
        assert_eq!(
            mux.panels.iter().find(|p| p.id == id).unwrap().state(),
            PanelState::Working,
            "a cached not-ours conversation stays unclaimed"
        );
        mux.shutdown();
    }

    /// A head naming two known conversations cannot be disambiguated: neither
    /// panel is touched, and the verdict is NOT cached (the anomaly stays
    /// observable on every signal).
    #[tokio::test]
    async fn unbound_ambiguous_lineage_claims_no_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let a = panel_with_known_id(&mut mux, "conv-a");
        let b = panel_with_known_id(&mut mux, "conv-b");
        let cwd = mux.session.repo_path.clone();

        let transcript = tmp.path().join("t.jsonl");
        std::fs::write(
            &transcript,
            "{\"session_id\":\"conv-a\"}\n{\"session_id\":\"conv-b\"}\n{}\n",
        )
        .unwrap();

        mux.handle_unbound_signal(
            unbound_stop("conv-fork", Some(&transcript), &cwd),
            None,
            None,
        );

        for id in [a, b] {
            assert_eq!(
                mux.panels.iter().find(|p| p.id == id).unwrap().state(),
                PanelState::Working,
                "ambiguous lineage must claim neither panel"
            );
        }
        assert!(
            !mux.unbound_unclaimed.contains("conv-fork"),
            "ambiguity is not cached — it must stay observable"
        );
        mux.shutdown();
    }

    /// No conversation id in the payload → nothing to match or cache.
    #[tokio::test]
    async fn unbound_without_a_conversation_id_is_unclaimed() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-known");

        let sig = UnboundSignal::now(TurnKind::Stop, None, serde_json::json!({}));
        mux.handle_unbound_signal(sig, None, None);

        assert_eq!(
            mux.panels.iter().find(|p| p.id == id).unwrap().state(),
            PanelState::Working
        );
        assert!(mux.unbound_unclaimed.is_empty(), "nothing to cache by");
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
        let cwd = mux.session.repo_path.clone();
        mux.enqueue_question_notice(PanelId::new(), "reviewer".into(), "which API?".into());

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        mux.handle_unbound_signal(unbound_stop("conv-main", None, &cwd), Some(tx), None);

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
        let cwd = mux.session.repo_path.clone();
        mux.enqueue_question_notice(PanelId::new(), "reviewer".into(), "pending?".into());

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        mux.handle_unbound_signal(unbound_stop("conv-sub", None, &cwd), Some(tx), None);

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

    /// The head scanner: both id spellings are collected, only top-level
    /// fields count, the unterminated tail is skipped, and a complete read
    /// reports `complete = true`.
    #[test]
    fn transcript_head_scan_collects_top_level_ids_only() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("t.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"sessionId\":\"camel\"}\n",
                "{\"session_id\":\"snake\"}\n",
                "{\"message\":{\"session_id\":\"nested\"}}\n",
                "not json\n",
                "{\"session_id\":\"tail-partial\"",
            ),
        )
        .unwrap();
        let (ids, complete) = transcript_head_session_ids(&path).expect("readable");
        assert!(complete, "the whole file fits under the cap");
        assert!(ids.contains("camel") && ids.contains("snake"));
        assert!(
            !ids.contains("nested"),
            "a nested mention must not create lineage"
        );
        assert!(
            !ids.contains("tail-partial"),
            "the unterminated tail line is skipped"
        );
    }

    /// A missing file is `None` (transient — never cached by the caller).
    #[test]
    fn transcript_head_scan_of_a_missing_file_is_none() {
        assert!(transcript_head_session_ids(Path::new("/nonexistent/t.jsonl")).is_none());
    }

    /// A `derived-from` record contributes the conversations it continues
    /// (`clear`, `compact`), never the parent of a nested run (`subprocess`).
    #[test]
    fn transcript_head_scan_follows_continuations_only() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("t.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"derived-from\",\"sessionId\":\"conv-new\",\"sessions\":[",
                "{\"id\":\"conv-cleared\",\"via\":\"clear\"},",
                "{\"id\":\"conv-compacted\",\"via\":\"compact\"},",
                "{\"id\":\"conv-parent\",\"via\":\"subprocess\"}]}\n",
            ),
        )
        .unwrap();
        let (ids, _) = transcript_head_session_ids(&path).unwrap();
        let mut ids: Vec<_> = ids.into_iter().collect();
        ids.sort();
        assert_eq!(ids, vec!["conv-cleared", "conv-compacted", "conv-new"]);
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
        let cwd = mux.session.repo_path.clone();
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

        let mut stop = unbound_stop("conv-known", None, &cwd);
        stop.sends_taken = vec![taken];
        mux.handle_unbound_signal(stop, None, None);
        assert_eq!(mux.sends.entered(id), [queued]);
        assert_eq!(
            state_of(&mux, id),
            PanelState::Working,
            "the queued send's turn"
        );

        let mut stop = unbound_stop("conv-known", None, &cwd);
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

    /// An env-less Stop of a conversation `/clear` started from a panel's is
    /// that panel's, claimed through its transcript's `derived-from` record.
    #[tokio::test]
    async fn a_cleared_conversation_is_claimed_through_its_derived_from_record() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let transcript = tmp.path().join("cleared.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                "{\"type\":\"derived-from\",\"sessionId\":\"conv-b\",\"sessions\":",
                "[{\"id\":\"conv-a\",\"via\":\"clear\"}]}\n",
                "{\"type\":\"user\",\"sessionId\":\"conv-b\"}\n",
            ),
        )
        .unwrap();

        let stop = unbound_stop("conv-b", Some(&transcript), &mux.session.repo_path);
        mux.ingest_signal(SignalEvent::Unbound(stop), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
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
        let mark = mux.manifests[&id].mark();

        let notify = serde_json::json!({ "type": "agent-turn-complete" });
        let mut stop = env_stop(&mux, id, None, notify);
        if let SignalEvent::Turn(s) = &mut stop {
            s.last_message = Some("3 findings".into());
        }
        mux.ingest_signal(stop, None, None);

        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert_eq!(
            mux.manifests[&id].last_message_since(mark),
            Some("3 findings")
        );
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
