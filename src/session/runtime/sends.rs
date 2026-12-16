//! The sends caucus pasted to claude panels, each known by the marker line
//! its text ends with (`docs/design.md` §7.11).

use std::collections::{HashMap, VecDeque};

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

/// The Enter caucus wrote for a send whose text carries no marker (a slash
/// command, a `!` line): the submit it causes names no send.
struct Unmarked {
    kind: Submission,
    /// The input offset past that Enter.
    end: u64,
}

/// Every marked send caucus pasted to a panel that no Stop has reported
/// claude took. A record is made at its paste, and removed only by a Stop
/// that reports it ([`SendBook::take_reported`]), by the panel's
/// conversation changing or the panel going ([`SendBook::forget`]), by the
/// reconcile of a lost turn that opened after its paste
/// ([`SendBook::lost_turn`]), or by the user taking its line before its
/// Enter ([`SendBook::dropped`]).
///
/// Beside them, in the order written, the unmarked sends entered whose
/// submit has not come: a submit naming no send takes the oldest one
/// entered before it fired ([`SendBook::take_unmarked`]), and a Stop that
/// fired after one's Enter ends it, since its submit would have come first.
#[derive(Default)]
pub(super) struct SendBook {
    marked: HashMap<PanelId, Vec<Record>>,
    unmarked: HashMap<PanelId, VecDeque<Unmarked>>,
}

impl SendBook {
    /// `id` was pasted to `panel` as a send of `kind`, once the panel had
    /// opened `turns` capture turns.
    pub(super) fn paste(&mut self, panel: PanelId, id: SendId, kind: Submission, turns: usize) {
        self.marked.entry(panel).or_default().push(Record {
            id,
            kind,
            state: State::Pasted,
            pasted_at: turns,
        });
    }

    /// The sends `ids` on `panel` were submitted. Returns what their turn
    /// opens as, the highest [`Submission`] of theirs; `None` when caucus
    /// knows none of them.
    pub(super) fn enter(&mut self, panel: PanelId, ids: &[SendId]) -> Option<Submission> {
        let mut kind = None;
        for record in self.marked.get_mut(&panel)?.iter_mut() {
            if ids.contains(&record.id) {
                record.state = State::Entered;
                kind = kind.max(Some(record.kind));
            }
        }
        kind
    }

    /// caucus wrote the Enter of a send of `kind` to `panel` whose text has
    /// no marker, `end` the input offset past it.
    pub(super) fn unmarked(&mut self, panel: PanelId, kind: Submission, end: u64) {
        self.unmarked
            .entry(panel)
            .or_default()
            .push_back(Unmarked { kind, end });
    }

    /// The kind of the unmarked send a submit on `panel` that names no send
    /// took: the oldest one entered before the hook fired, `entered` the
    /// input offset past the last Enter then. `None`, when there is none or
    /// `entered` is not known, makes the submit someone else's.
    pub(super) fn take_unmarked(
        &mut self,
        panel: PanelId,
        entered: Option<u64>,
    ) -> Option<Submission> {
        let entered = entered?;
        let queue = self.unmarked.get_mut(&panel)?;
        if queue.front()?.end > entered {
            return None;
        }
        let taken = queue.pop_front()?;
        if queue.is_empty() {
            self.unmarked.remove(&panel);
        }
        Some(taken.kind)
    }

    /// Drop the sends of `panel` a Stop reports claude took (`taken`), and
    /// say whether one submitted is left: claude runs it as a turn to come.
    /// The unmarked sends entered before the Stop fired (`entered`) go too.
    pub(super) fn take_reported(
        &mut self,
        panel: PanelId,
        taken: &[SendId],
        entered: Option<u64>,
    ) -> bool {
        if let (Some(entered), Some(queue)) = (entered, self.unmarked.get_mut(&panel)) {
            queue.retain(|u| u.end > entered);
            if queue.is_empty() {
                self.unmarked.remove(&panel);
            }
        }
        let Some(records) = self.marked.get_mut(&panel) else {
            return false;
        };
        records.retain(|r| !taken.contains(&r.id));
        let left = records.iter().any(|r| r.state == State::Entered);
        if records.is_empty() {
            self.marked.remove(&panel);
        }
        left
    }

    /// The turn `panel` opened as its capture turn `opened` was lost: the
    /// sends pasted before it opened were its own or an earlier turn's, and
    /// go; one pasted while it ran waits for its own turn.
    pub(super) fn lost_turn(&mut self, panel: PanelId, opened: usize) {
        if let Some(records) = self.marked.get_mut(&panel) {
            records.retain(|r| r.pasted_at > opened);
            if records.is_empty() {
                self.marked.remove(&panel);
            }
        }
    }

    /// The user took the line holding `id`'s paste on `panel` before its
    /// Enter: whatever they submit is theirs.
    pub(super) fn dropped(&mut self, panel: PanelId, id: SendId) {
        if let Some(records) = self.marked.get_mut(&panel) {
            records.retain(|r| r.id != id);
            if records.is_empty() {
                self.marked.remove(&panel);
            }
        }
    }

    /// Forget every send of `panel`: its conversation changed, so no Stop
    /// will report them, or it is gone.
    pub(super) fn forget(&mut self, panel: PanelId) {
        self.marked.remove(&panel);
        self.unmarked.remove(&panel);
    }

    /// The sends of `panel` submitted and not yet reported taken.
    #[cfg(test)]
    pub(super) fn entered(&self, panel: PanelId) -> Vec<SendId> {
        self.marked.get(&panel).map_or_else(Vec::new, |records| {
            records
                .iter()
                .filter(|r| r.state == State::Entered)
                .map(|r| r.id)
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Submission::{TaskEnvelope, Unwatched, Work};

    /// A submit naming no send is the oldest unmarked send's whose Enter
    /// came before it fired, in turn; one that fired before every Enter, or
    /// at no known offset, is no send's.
    #[test]
    fn a_submit_naming_no_send_takes_the_oldest_unmarked_send_entered_before_it() {
        let (mut book, panel) = (SendBook::default(), PanelId::new());
        book.unmarked(panel, Unwatched, 10);
        book.unmarked(panel, Work, 20);
        assert_eq!(book.take_unmarked(panel, None), None);
        assert_eq!(book.take_unmarked(panel, Some(9)), None);
        assert_eq!(book.take_unmarked(panel, Some(20)), Some(Unwatched));
        assert_eq!(book.take_unmarked(panel, Some(20)), Some(Work));
        assert_eq!(book.take_unmarked(panel, Some(30)), None);
    }

    /// A Stop that fired after an unmarked send's Enter ends it; one entered
    /// after the Stop, or a Stop at no known offset, leaves it.
    #[test]
    fn a_stop_ends_the_unmarked_sends_entered_before_it() {
        let (mut book, panel) = (SendBook::default(), PanelId::new());
        book.unmarked(panel, Unwatched, 10);
        book.unmarked(panel, Unwatched, 20);
        assert!(!book.take_reported(panel, &[], Some(15)));
        book.take_reported(panel, &[], None);
        assert_eq!(book.take_unmarked(panel, Some(20)), Some(Unwatched));
        assert_eq!(book.take_unmarked(panel, Some(99)), None);
    }

    /// Sends one submit names open its turn as the highest of their kinds.
    #[test]
    fn sends_submitted_together_open_as_the_highest_kind() {
        let panel = PanelId::new();
        for (kinds, want) in [
            ([TaskEnvelope, Unwatched], Unwatched),
            ([Unwatched, Work], Work),
            ([Work, TaskEnvelope], Work),
        ] {
            let mut book = SendBook::default();
            let ids = [SendId::new(), SendId::new()];
            for (id, kind) in ids.iter().zip(kinds) {
                book.paste(panel, *id, kind, 0);
            }
            assert_eq!(book.enter(panel, &ids), Some(want), "{kinds:?}");
        }
    }
}
