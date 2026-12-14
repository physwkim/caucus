//! Which conversation a panel's `/clear` moved it to (`docs/design.md` §7.10).
//!
//! **Invariant.** A panel MUST move to the conversation a `/clear` started
//! only when that start is proven to continue the panel's conversation — it
//! is the first `/clear` start after the panel's own `SessionEnd(clear)`, or
//! its transcript's `derived-from` record names that conversation via
//! `clear` — and every start held here MUST be decided, adopted or dropped,
//! exactly once. [`ClearPairings`] is the only owner: its map is private, and
//! every way out of it returns the [`Decision`]s the runtime applies.
//!
//! The end proves the start by order. A lifecycle post returns only once
//! caucus has queued its line (`signal::post::run_lifecycle`), and Claude
//! fires `SessionStart(clear)` only after the `SessionEnd` hooks return, so the
//! start an end announces reaches caucus after that end, on this machine and
//! through a sub-host alike. A start that came first is not that end's.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::session::id::PanelId;
use crate::signal::LifecycleSignal;

/// How long an end waits for its start, and a held start for its
/// transcript: Claude starts the conversation, and writes its transcript,
/// only after every hook of the event before has returned.
pub(super) const CLEAR_PROOF_WAIT: Duration = Duration::from_secs(120);

/// One panel's `/clear` under way.
#[derive(Debug)]
enum Pairing {
    /// The panel's own conversation ended by `/clear`: the next start is the
    /// one it announced.
    Ended { since: Instant },
    /// Starts no end of the panel's came before, oldest first, each waiting
    /// for its transcript. Never empty.
    Held(Vec<Held>),
}

#[derive(Debug)]
struct Held {
    start: LifecycleSignal,
    since: Instant,
}

/// What a held start's transcript says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Proof {
    /// `/clear` started it from the panel's conversation.
    Continues,
    /// It names another conversation, or none.
    Other,
    /// Not written as far as its `derived-from` record yet.
    Pending,
    /// Nothing here can read it: a sub-host panel's, or no path given.
    Unreadable,
}

/// The fate of one `/clear` start.
#[derive(Debug)]
pub(super) enum Decision {
    Adopt(LifecycleSignal),
    Drop {
        start: LifecycleSignal,
        why: &'static str,
    },
}

/// Every panel's `/clear` under way.
#[derive(Debug, Default)]
pub(super) struct ClearPairings {
    by_panel: HashMap<PanelId, Pairing>,
}

impl ClearPairings {
    /// The panel's own conversation ended by `/clear`. A start held before it
    /// is not the one it announced.
    pub(super) fn ended(&mut self, panel: PanelId, now: Instant) -> Vec<Decision> {
        match self.by_panel.insert(panel, Pairing::Ended { since: now }) {
            Some(Pairing::Held(held)) => drop_all(held, "it came before the panel's own end"),
            _ => Vec::new(),
        }
    }

    /// A `/clear` start naming another conversation than the panel's: the
    /// one an open end announced, or held for [`Self::decide`].
    pub(super) fn started(&mut self, start: LifecycleSignal, now: Instant) -> Vec<Decision> {
        let panel = start.panel_id;
        let held = Held { start, since: now };
        match self.by_panel.remove(&panel) {
            Some(Pairing::Ended { .. }) => return vec![Decision::Adopt(held.start)],
            Some(Pairing::Held(mut all)) => {
                all.push(held);
                self.by_panel.insert(panel, Pairing::Held(all));
            }
            None => {
                self.by_panel.insert(panel, Pairing::Held(vec![held]));
            }
        }
        Vec::new()
    }

    /// The panel's own conversation went on: no `/clear` is under way.
    pub(super) fn went_on(&mut self, panel: PanelId) -> Vec<Decision> {
        match self.by_panel.remove(&panel) {
            Some(Pairing::Held(held)) => drop_all(held, "the panel's own conversation went on"),
            _ => Vec::new(),
        }
    }

    /// Decide `panel`'s held starts by what `proof` reads in their
    /// transcripts, and close an end no start followed in time. The first
    /// start proven adopts, and closes the `/clear` for the rest.
    pub(super) fn decide(
        &mut self,
        panel: PanelId,
        now: Instant,
        mut proof: impl FnMut(&LifecycleSignal) -> Proof,
    ) -> Vec<Decision> {
        let held = match self.by_panel.remove(&panel) {
            None => return Vec::new(),
            Some(Pairing::Ended { since }) => {
                if now.duration_since(since) < CLEAR_PROOF_WAIT {
                    self.by_panel.insert(panel, Pairing::Ended { since });
                }
                return Vec::new();
            }
            Some(Pairing::Held(held)) => held,
        };
        let mut decided = Vec::new();
        let mut waiting = Vec::new();
        let mut rest = held.into_iter();
        while let Some(held) = rest.next() {
            let why = match proof(&held.start) {
                Proof::Continues => {
                    decided.push(Decision::Adopt(held.start));
                    let others = waiting.into_iter().chain(rest);
                    decided.extend(drop_all(others, "the panel moved to another /clear start"));
                    return decided;
                }
                Proof::Other => "it was cleared from another conversation",
                Proof::Unreadable => "no end of the panel's came before it to prove it",
                Proof::Pending if now.duration_since(held.since) >= CLEAR_PROOF_WAIT => {
                    "its transcript proved nothing in time"
                }
                Proof::Pending => {
                    waiting.push(held);
                    continue;
                }
            };
            decided.push(Decision::Drop {
                start: held.start,
                why,
            });
        }
        if !waiting.is_empty() {
            self.by_panel.insert(panel, Pairing::Held(waiting));
        }
        decided
    }

    /// The panels with a `/clear` under way.
    pub(super) fn panels(&self) -> Vec<PanelId> {
        self.by_panel.keys().copied().collect()
    }
}

fn drop_all(held: impl IntoIterator<Item = Held>, why: &'static str) -> Vec<Decision> {
    held.into_iter()
        .map(|h| Decision::Drop {
            start: h.start,
            why,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::id::SessionId;
    use crate::signal::LifecycleKind;

    /// One step of a generated `/clear` history.
    #[derive(Debug, Clone, Copy)]
    enum Step {
        /// The panel's own `SessionEnd(clear)`.
        End,
        /// A start whose transcript, once written, reads as this (`Pending`:
        /// never written).
        Start(Proof),
        /// Every transcript so far is written.
        Write,
        /// The panel's own conversation went on.
        WentOn,
        /// A tick, past every deadline or not.
        Tick { late: bool },
    }

    const STEPS: [Step; 9] = [
        Step::End,
        Step::Start(Proof::Continues),
        Step::Start(Proof::Other),
        Step::Start(Proof::Pending),
        Step::Start(Proof::Unreadable),
        Step::Write,
        Step::WentOn,
        Step::Tick { late: false },
        Step::Tick { late: true },
    ];

    /// Every history of up to five steps, closed by a late tick, keeps the
    /// invariant: each start is decided exactly once; one is adopted only
    /// when an open end announced it (and then at once) or its written
    /// transcript continues the panel's conversation; a start an end of the
    /// panel's came after is never adopted; and an adoption decides every
    /// start held with it.
    #[test]
    fn every_clear_start_is_decided_once_and_only_on_proof() {
        let mut frontier: Vec<Vec<Step>> = vec![Vec::new()];
        let mut checked = 0;
        for _ in 0..=5 {
            for history in &frontier {
                Model::new(history).run();
                checked += 1;
            }
            frontier = frontier
                .iter()
                .flat_map(|h| {
                    STEPS.iter().map(move |s| {
                        let mut h = h.clone();
                        h.push(*s);
                        h
                    })
                })
                .collect();
        }
        assert!(checked > 60_000, "{checked} histories");
    }

    /// The reference the owner is checked against: per start, its final
    /// proof and what came around it.
    struct Model<'a> {
        history: &'a [Step],
        panel: PanelId,
        session: SessionId,
        pairings: ClearPairings,
        now: Instant,
        proofs: Vec<Proof>,
        announced: Vec<bool>,
        end_after: Vec<bool>,
        decided: Vec<u32>,
        written: usize,
        end_open: bool,
    }

    impl<'a> Model<'a> {
        fn new(history: &'a [Step]) -> Self {
            Self {
                history,
                panel: PanelId::new(),
                session: SessionId::new(),
                pairings: ClearPairings::default(),
                now: Instant::now(),
                proofs: Vec::new(),
                announced: Vec::new(),
                end_after: Vec::new(),
                decided: Vec::new(),
                written: 0,
                end_open: false,
            }
        }

        fn held(&self) -> Vec<usize> {
            (0..self.proofs.len())
                .filter(|&n| self.decided[n] == 0)
                .collect()
        }

        fn proof_now(&self, n: usize) -> Proof {
            match self.proofs[n] {
                Proof::Unreadable => Proof::Unreadable,
                _ if n >= self.written => Proof::Pending,
                proof => proof,
            }
        }

        fn run(mut self) {
            for &step in self.history {
                self.step(step);
            }
            self.step(Step::Tick { late: true });
            let history = self.history;
            assert!(
                self.decided.iter().all(|&d| d == 1),
                "{history:?}: decisions per start {:?}",
                self.decided
            );
            assert!(self.pairings.panels().is_empty(), "{history:?}: left open");
        }

        fn step(&mut self, step: Step) {
            let held = self.held();
            let out = match step {
                Step::End => {
                    for &n in &held {
                        self.end_after[n] = true;
                    }
                    self.end_open = true;
                    self.pairings.ended(self.panel, self.now)
                }
                Step::Start(proof) => {
                    let n = self.proofs.len();
                    self.proofs.push(proof);
                    self.announced.push(self.end_open);
                    self.end_after.push(false);
                    self.decided.push(0);
                    let start = LifecycleSignal::now(
                        self.session,
                        self.panel,
                        LifecycleKind::SessionStart {
                            source: "clear".into(),
                        },
                        serde_json::json!({ "session_id": n }),
                    );
                    let out = self.pairings.started(start, self.now);
                    if std::mem::take(&mut self.end_open) {
                        assert!(
                            matches!(out.as_slice(), [Decision::Adopt(s)] if index(s) == n),
                            "{:?}: the start after an open end is adopted at once",
                            self.history
                        );
                    }
                    out
                }
                Step::Write => {
                    self.written = self.proofs.len();
                    Vec::new()
                }
                Step::WentOn => {
                    self.end_open = false;
                    let out = self.pairings.went_on(self.panel);
                    assert!(out.iter().all(|d| matches!(d, Decision::Drop { .. })));
                    out
                }
                Step::Tick { late } => {
                    if late {
                        self.now += CLEAR_PROOF_WAIT;
                        self.end_open = false;
                    }
                    let proofs: Vec<Proof> =
                        (0..self.proofs.len()).map(|n| self.proof_now(n)).collect();
                    let out = self
                        .pairings
                        .decide(self.panel, self.now, |s| proofs[index(s)]);
                    if held.iter().any(|&n| proofs[n] == Proof::Continues) {
                        assert!(
                            out.iter().any(|d| matches!(d, Decision::Adopt(_))),
                            "{:?}: a proven start waits",
                            self.history
                        );
                    }
                    out
                }
            };
            self.apply(
                out,
                if matches!(step, Step::Tick { .. }) {
                    &held
                } else {
                    &[]
                },
            );
        }

        fn apply(&mut self, out: Vec<Decision>, held_with: &[usize]) {
            let history = self.history;
            let mut adopted = None;
            for d in &out {
                let (Decision::Adopt(s) | Decision::Drop { start: s, .. }) = d;
                let n = index(s);
                self.decided[n] += 1;
                if matches!(d, Decision::Adopt(_)) {
                    assert!(adopted.is_none(), "{history:?}: two adoptions at once");
                    adopted = Some(n);
                }
            }
            let Some(n) = adopted else {
                return;
            };
            assert!(
                self.announced[n] || (n < self.written && self.proofs[n] == Proof::Continues),
                "{history:?}: start {n} adopted without proof"
            );
            assert!(
                !self.end_after[n],
                "{history:?}: start {n} came before an end"
            );
            for &h in held_with {
                assert_eq!(
                    self.decided[h], 1,
                    "{history:?}: start {h} outlived {n}'s adoption"
                );
            }
        }
    }

    fn index(start: &LifecycleSignal) -> usize {
        start.raw_hook_payload["session_id"].as_u64().unwrap() as usize
    }
}
