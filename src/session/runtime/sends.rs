//! The sends caucus pasted to claude panels, each known by the marker line
//! its text ends with (`docs/design.md` §7.11).

use std::collections::HashMap;

use super::input::Submission;
use crate::session::id::{PanelId, SendId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Its Enter is not written: the paste sits in the input.
    Pasted,
    /// Submitted: its Enter was written, or a submit carried its marker.
    Entered,
}

struct Record {
    id: SendId,
    kind: Submission,
    state: State,
    /// How many capture turns the panel had opened at the paste.
    pasted_at: usize,
}

/// Every marked send caucus pasted to a panel that no Stop has reported
/// claude took. A record is made at its paste, and removed only by a Stop
/// that reports it ([`SendBook::take_reported`]), by the panel's
/// conversation changing or the panel going ([`SendBook::forget`]), by the
/// reconcile of a lost turn that opened after its paste
/// ([`SendBook::lost_turn`]), or by the user taking its line before its
/// Enter ([`SendBook::dropped`]).
#[derive(Default)]
pub(super) struct SendBook(HashMap<PanelId, Vec<Record>>);

impl SendBook {
    /// `id` was pasted to `panel` as a send of `kind`, once the panel had
    /// opened `turns` capture turns.
    pub(super) fn paste(&mut self, panel: PanelId, id: SendId, kind: Submission, turns: usize) {
        self.0.entry(panel).or_default().push(Record {
            id,
            kind,
            state: State::Pasted,
            pasted_at: turns,
        });
    }

    /// The sends `ids` on `panel` were submitted. Returns what their turn
    /// opens as: a prompt's kind over a task envelope's; `None` when caucus
    /// knows none of them.
    pub(super) fn enter(&mut self, panel: PanelId, ids: &[SendId]) -> Option<Submission> {
        let mut kind = None;
        for record in self.0.get_mut(&panel)?.iter_mut() {
            if ids.contains(&record.id) {
                record.state = State::Entered;
                if kind != Some(Submission::Work) {
                    kind = Some(record.kind);
                }
            }
        }
        kind
    }

    /// Drop the sends of `panel` a Stop reports claude took (`taken`), and
    /// say whether one submitted is left: claude runs it as a turn to come.
    pub(super) fn take_reported(&mut self, panel: PanelId, taken: &[SendId]) -> bool {
        let Some(records) = self.0.get_mut(&panel) else {
            return false;
        };
        records.retain(|r| !taken.contains(&r.id));
        let left = records.iter().any(|r| r.state == State::Entered);
        if records.is_empty() {
            self.0.remove(&panel);
        }
        left
    }

    /// The turn `panel` opened as its capture turn `opened` was lost: the
    /// sends pasted before it opened were its own or an earlier turn's, and
    /// go; one pasted while it ran waits for its own turn.
    pub(super) fn lost_turn(&mut self, panel: PanelId, opened: usize) {
        if let Some(records) = self.0.get_mut(&panel) {
            records.retain(|r| r.pasted_at > opened);
            if records.is_empty() {
                self.0.remove(&panel);
            }
        }
    }

    /// The user took the line holding `id`'s paste on `panel` before its
    /// Enter: whatever they submit is theirs.
    pub(super) fn dropped(&mut self, panel: PanelId, id: SendId) {
        if let Some(records) = self.0.get_mut(&panel) {
            records.retain(|r| r.id != id);
            if records.is_empty() {
                self.0.remove(&panel);
            }
        }
    }

    /// Forget every send of `panel`: its conversation changed, so no Stop
    /// will report them, or it is gone.
    pub(super) fn forget(&mut self, panel: PanelId) {
        self.0.remove(&panel);
    }

    /// The sends of `panel` submitted and not yet reported taken.
    #[cfg(test)]
    pub(super) fn entered(&self, panel: PanelId) -> Vec<SendId> {
        self.0.get(&panel).map_or_else(Vec::new, |records| {
            records
                .iter()
                .filter(|r| r.state == State::Entered)
                .map(|r| r.id)
                .collect()
        })
    }
}
