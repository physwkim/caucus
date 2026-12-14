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
//! The same resolution proves a signal posted *with* env whose conversation is
//! not the named panel's (`handle_bound_signal`): the env is inherited, so a
//! nested `claude` an agent runs posts under its panel's identity — its
//! conversation id is what gives it away (`docs/design.md` §7.10).
//!
//! A conversation judged not-ours after a complete lineage read is cached
//! (`Multiplexer::unbound_unclaimed`) so ordinary env-less Claude sessions on
//! the machine do not cost a transcript read per turn. A panel spawned later
//! is matched by rule 1 before the cache is consulted, so the cache can never
//! shadow a real panel.

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use tracing::{debug, warn};

use super::clear::Proof;
use super::*;
use crate::signal::{LifecycleKind, LifecycleSignal, StopDirective, TurnSignal, UnboundSignal};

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
fn payload_conversation(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get("session_id")
        .and_then(serde_json::Value::as_str)
}

impl Multiplexer {
    /// Whether a signal carrying `payload` is `panel`'s own: it names the
    /// conversation the panel runs, or no conversation at all (codex notify,
    /// whose command line names the panel and is inherited by nothing).
    fn is_panels_own(&self, panel: PanelId, payload: &serde_json::Value) -> bool {
        match payload_conversation(payload) {
            None => true,
            Some(sid) => {
                self.manifests
                    .get(&panel)
                    .and_then(|m| m.claude_session_id())
                    == Some(sid)
            }
        }
    }

    /// Ingest a turn signal posted with the `CAUCUS_*` env. The env names a
    /// panel, but every process the agent starts inherits it — a nested
    /// `claude` posts under the panel's identity too — so the signal counts
    /// for that panel only when it names the panel's conversation. Any other
    /// conversation must be proven like an env-less signal.
    pub(super) fn handle_bound_signal(
        &mut self,
        sig: TurnSignal,
        reply: Option<tokio::sync::oneshot::Sender<StopDirective>>,
        source: Option<&str>,
    ) {
        if self.is_panels_own(sig.panel_id, &sig.raw_hook_payload) {
            return self.handle_signal_with_reply(sig, reply);
        }
        debug!(
            panel = %sig.panel_id,
            claude_session_id = ?payload_conversation(&sig.raw_hook_payload),
            "turn signal names another conversation than its panel's; resolving it"
        );
        let unbound = UnboundSignal {
            unbound: true,
            ts: sig.ts,
            kind: sig.kind,
            claude_session_id: payload_conversation(&sig.raw_hook_payload).map(str::to_string),
            transcript_path: sig.transcript_path,
            cwd: sig
                .raw_hook_payload
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map(std::path::PathBuf::from),
            last_message: sig.last_message,
            raw_hook_payload: sig.raw_hook_payload,
        };
        self.handle_unbound_signal(unbound, reply, source);
    }

    /// Ingest a lifecycle signal, under the same rule as
    /// [`Self::handle_bound_signal`]: only the panel's own conversation acts
    /// on it. The one exception is the conversation `/clear` starts, which
    /// names a new conversation: [`super::clear::ClearPairings`] decides
    /// whether it is the panel's — a nested `claude -p /clear` ends and starts
    /// conversations that are not, so it moves nothing.
    pub(super) fn handle_bound_lifecycle(&mut self, sig: LifecycleSignal) {
        let panel = sig.panel_id;
        let own = self.is_panels_own(panel, &sig.raw_hook_payload);
        let now = Instant::now();
        match &sig.kind {
            LifecycleKind::SessionEnd { reason } if own => {
                if reason == "clear" {
                    let decided = self.clears.ended(panel, now);
                    self.apply_clear_decisions(decided);
                }
            }
            LifecycleKind::SessionStart { source } if !own && source == "clear" => {
                let decided = self.clears.started(sig, now);
                self.apply_clear_decisions(decided);
                self.decide_clears(panel, now);
            }
            _ if own => {
                let decided = self.clears.went_on(panel);
                self.apply_clear_decisions(decided);
                self.handle_lifecycle(sig);
            }
            _ => debug!(
                %panel,
                claude_session_id = ?payload_conversation(&sig.raw_hook_payload),
                "lifecycle signal names another conversation than its panel's; dropped"
            ),
        }
    }

    /// Decide every held `/clear` start by its transcript, which Claude
    /// writes only after the `SessionStart` hook has returned.
    pub fn poll_held_clears(&mut self) {
        let now = Instant::now();
        for panel in self.clears.panels() {
            self.decide_clears(panel, now);
        }
    }

    fn decide_clears(&mut self, panel: PanelId, now: Instant) {
        let readable = self.panel_runs_on(panel, None);
        let current = self
            .manifests
            .get(&panel)
            .and_then(|m| m.claude_session_id())
            .map(str::to_string);
        let decided = self.clears.decide(panel, now, |start| {
            clear_proof(readable, current.as_deref(), start)
        });
        self.apply_clear_decisions(decided);
    }

    pub(super) fn apply_clear_decisions(&mut self, decided: Vec<super::clear::Decision>) {
        for decision in decided {
            match decision {
                super::clear::Decision::Adopt(start) => self.adopt_clear(start),
                super::clear::Decision::Drop { start, why } => debug!(
                    panel = %start.panel_id,
                    claude_session_id = ?payload_conversation(&start.raw_hook_payload),
                    why,
                    "a /clear start that is not the panel's; dropped"
                ),
            }
        }
    }

    /// Move the panel to the conversation its `/clear` started and close the
    /// command.
    fn adopt_clear(&mut self, start: LifecycleSignal) {
        let panel = start.panel_id;
        if let Some(sid) = payload_conversation(&start.raw_hook_payload)
            && let Some(manifest) = self.manifests.get_mut(&panel)
        {
            if let Err(err) =
                crate::agent::manifest::record_conversation(manifest, &self.session.root_dir, sid)
            {
                warn!(%panel, error = %err, "manifest conversation write failed");
            }
            self.persist_record();
        }
        self.handle_lifecycle(start);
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

/// What `start`'s transcript proves about the panel whose conversation is
/// `current`. `readable` is whether the panel runs on this machine: a
/// sub-host's transcripts are not readable here (§7.8).
fn clear_proof(readable: bool, current: Option<&str>, start: &LifecycleSignal) -> Proof {
    let transcript = start
        .raw_hook_payload
        .get("transcript_path")
        .and_then(serde_json::Value::as_str);
    let Some(transcript) = transcript.filter(|_| readable) else {
        return Proof::Unreadable;
    };
    match cleared_from(Path::new(transcript)) {
        None => Proof::Pending,
        Some(from) if current.is_some_and(|c| from.iter().any(|f| f == c)) => Proof::Continues,
        Some(_) => Proof::Other,
    }
}

/// The conversations the transcript at `path` says `/clear` started it from:
/// `None` until it is written as far as its `derived-from` record, empty when
/// a message comes first. The record follows only bookkeeping records, so the
/// read stops at the first message; [`TRANSCRIPT_HEAD_CAP`] bounds it.
fn cleared_from(path: &Path) -> Option<Vec<String>> {
    use std::io::{BufRead, Read};
    let file = std::fs::File::open(path).ok()?;
    let mut head = std::io::BufReader::new(file.take(TRANSCRIPT_HEAD_CAP as u64));
    let mut line = Vec::new();
    loop {
        line.clear();
        head.read_until(b'\n', &mut line).ok()?;
        // End of what is written, or a record still being appended.
        if line.last() != Some(&b'\n') {
            return None;
        }
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        match record.get("type").and_then(serde_json::Value::as_str) {
            Some("derived-from") => {}
            Some("user" | "assistant") => return Some(Vec::new()),
            _ => continue,
        }
        let sessions = record.get("sessions").and_then(serde_json::Value::as_array);
        return Some(
            sessions
                .into_iter()
                .flatten()
                .filter(|s| s.get("via").and_then(serde_json::Value::as_str) == Some("clear"))
                .filter_map(|s| s.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect(),
        );
    }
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

    /// A Stop as a hook posts it with the panel's inherited env.
    fn env_stop(mux: &Multiplexer, panel: PanelId, payload: serde_json::Value) -> SignalEvent {
        SignalEvent::Turn(TurnSignal::now(
            mux.session.id,
            panel,
            TurnKind::Stop,
            Some("mcp__alpha__alpha_ping".into()),
            payload,
        ))
    }

    fn env_lifecycle(
        mux: &Multiplexer,
        panel: PanelId,
        kind: LifecycleKind,
        sid: &str,
    ) -> SignalEvent {
        SignalEvent::Lifecycle(LifecycleSignal::now(
            mux.session.id,
            panel,
            kind,
            serde_json::json!({ "session_id": sid }),
        ))
    }

    fn state_of(mux: &Multiplexer, panel: PanelId) -> PanelState {
        mux.panels.iter().find(|p| p.id == panel).unwrap().state()
    }

    /// A `claude -p` the main worker runs inherits its panel's env, so its
    /// Stop arrives naming the main panel. Its conversation is not the
    /// panel's and its transcript links to the panel only as `subprocess`:
    /// the panel stays working, the hook reply carries no round, nothing
    /// reaches the manifest or the lane-event stream, and the panel keeps its
    /// conversation. The panel's own Stop then settles it.
    #[tokio::test]
    async fn a_nested_claude_signal_does_not_count_for_its_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = panel_with_known_id(&mut mux, "conv-main");
        mux.main_panel_id = Some(main);
        mux.enqueue_question_notice(PanelId::new(), "reviewer".into(), "which API?".into());
        let transcript = tmp.path().join("nested.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                "{\"type\":\"derived-from\",\"sessionId\":\"conv-nested\",\"sessions\":",
                "[{\"id\":\"conv-main\",\"via\":\"subprocess\"}]}\n",
                "{\"type\":\"user\",\"sessionId\":\"conv-nested\"}\n",
            ),
        )
        .unwrap();
        let mut lanes = crate::agent::lane_bus::subscribe();

        let nested = env_stop(
            &mux,
            main,
            serde_json::json!({
                "session_id": "conv-nested",
                "cwd": mux.session.repo_path.display().to_string(),
                "transcript_path": transcript.display().to_string(),
            }),
        );
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        mux.ingest_signal(nested, Some(tx), None);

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

        mux.ingest_signal(
            env_stop(&mux, main, serde_json::json!({ "session_id": "conv-main" })),
            None,
            None,
        );
        assert_eq!(state_of(&mux, main), PanelState::Idle);
        mux.shutdown();
    }

    /// `claude -p /clear` run inside a panel ends and starts conversations
    /// that are not the panel's, so it moves nothing; the panel's own
    /// `/clear` — its conversation's `SessionEnd(clear)`, then
    /// `SessionStart(clear)` — moves it to the new one and closes the command.
    #[tokio::test]
    async fn only_the_panels_own_clear_moves_its_conversation() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let end = || LifecycleKind::SessionEnd {
            reason: "clear".into(),
        };
        let start = || LifecycleKind::SessionStart {
            source: "clear".into(),
        };

        mux.ingest_signal(env_lifecycle(&mux, id, end(), "conv-n1"), None, None);
        mux.ingest_signal(env_lifecycle(&mux, id, start(), "conv-n2"), None, None);
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-a"));
        assert_eq!(state_of(&mux, id), PanelState::Working);

        mux.ingest_signal(env_lifecycle(&mux, id, end(), "conv-a"), None, None);
        mux.ingest_signal(env_lifecycle(&mux, id, start(), "conv-b"), None, None);
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A `/clear` start of the panel `id`, naming `transcript` if any.
    fn clear_start(
        mux: &Multiplexer,
        id: PanelId,
        sid: &str,
        transcript: Option<&Path>,
    ) -> SignalEvent {
        let mut payload = serde_json::json!({ "session_id": sid });
        if let Some(path) = transcript {
            payload["transcript_path"] = path.display().to_string().into();
        }
        SignalEvent::Lifecycle(LifecycleSignal::now(
            mux.session.id,
            id,
            LifecycleKind::SessionStart {
                source: "clear".into(),
            },
            payload,
        ))
    }

    /// Write the head of `sid`'s transcript, cleared from `from`.
    fn write_cleared(path: &Path, sid: &str, from: &str) {
        let head = format!(
            "{{\"type\":\"mode\",\"sessionId\":\"{sid}\"}}\n\
             {{\"type\":\"derived-from\",\"sessionId\":\"{sid}\",\
             \"sessions\":[{{\"id\":\"{from}\",\"via\":\"clear\"}}]}}\n"
        );
        std::fs::write(path, head).unwrap();
    }

    /// A `/clear` start that reaches caucus without its panel's `SessionEnd`
    /// first (an install without that hook) is held, not dropped: the new
    /// transcript's `derived-from(via=clear)` record, which Claude writes
    /// after the hook returns, moves the panel and closes the command. A
    /// start whose record names another conversation moves nothing.
    #[tokio::test]
    async fn a_clear_start_without_its_end_waits_for_its_transcript() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let start =
            |mux: &Multiplexer, sid: &str, path: &Path| clear_start(mux, id, sid, Some(path));

        let nested = tmp.path().join("nested.jsonl");
        mux.ingest_signal(start(&mux, "conv-n", &nested), None, None);
        write_cleared(&nested, "conv-n", "conv-x");
        mux.poll_held_clears();
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-a"));
        assert_eq!(state_of(&mux, id), PanelState::Working);

        let own = tmp.path().join("own.jsonl");
        mux.ingest_signal(start(&mux, "conv-b", &own), None, None);
        mux.poll_held_clears();
        assert_eq!(
            state_of(&mux, id),
            PanelState::Working,
            "its transcript is not written yet"
        );
        write_cleared(&own, "conv-b", "conv-a");
        mux.poll_held_clears();
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// Every held `/clear` start is decided on its own: a nested one landing
    /// beside the panel's own does not displace it.
    #[tokio::test]
    async fn held_clear_starts_are_each_decided() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let own = tmp.path().join("own.jsonl");
        let nested = tmp.path().join("nested.jsonl");

        mux.ingest_signal(clear_start(&mux, id, "conv-b", Some(&own)), None, None);
        mux.ingest_signal(clear_start(&mux, id, "conv-n", Some(&nested)), None, None);
        write_cleared(&own, "conv-b", "conv-a");
        write_cleared(&nested, "conv-n", "conv-x");
        mux.poll_held_clears();
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// The panel's own `SessionEnd(clear)` proves the start after it, with no
    /// transcript to read, and never one held before it.
    #[tokio::test]
    async fn the_panels_own_end_pairs_only_the_start_after_it() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = panel_with_known_id(&mut mux, "conv-a");
        let nested = tmp.path().join("nested.jsonl");
        let end = LifecycleKind::SessionEnd {
            reason: "clear".into(),
        };

        mux.ingest_signal(clear_start(&mux, id, "conv-n", Some(&nested)), None, None);
        mux.ingest_signal(env_lifecycle(&mux, id, end, "conv-a"), None, None);
        mux.ingest_signal(clear_start(&mux, id, "conv-b", None), None, None);
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        write_cleared(&nested, "conv-n", "conv-b");
        mux.poll_held_clears();
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
        mux.shutdown();
    }

    /// A `/clear` whose `SessionEnd` never reached caucus (an install without
    /// that hook): the new conversation's first Stop is claimed through its
    /// transcript's `derived-from` record, which moves the panel to it.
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

        let stop = env_stop(
            &mux,
            id,
            serde_json::json!({
                "session_id": "conv-b",
                "cwd": mux.session.repo_path.display().to_string(),
                "transcript_path": transcript.display().to_string(),
            }),
        );
        mux.ingest_signal(stop, None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        assert_eq!(mux.manifests[&id].claude_session_id(), Some("conv-b"));
        mux.shutdown();
    }

    /// A codex panel runs no Claude conversation: a Claude hook's Stop under
    /// its env is a nested `claude`, while codex's own notify (which names no
    /// conversation) settles it.
    #[tokio::test]
    async fn a_claude_hook_does_not_count_for_a_codex_panel() {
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

        mux.ingest_signal(
            env_stop(&mux, id, serde_json::json!({ "session_id": "conv-nested" })),
            None,
            None,
        );
        assert_eq!(state_of(&mux, id), PanelState::Working);

        let notify = serde_json::json!({ "type": "agent-turn-complete", "thread-id": "t-1" });
        mux.ingest_signal(env_stop(&mux, id, notify), None, None);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }
}
