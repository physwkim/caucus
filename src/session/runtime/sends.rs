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
/// Beside them, the unmarked sends entered that no hook of the panel's
/// claude has fired after: the first that does settles one, as it ends a
/// local command ([`SendBook::hook`]).
#[derive(Default)]
pub(super) struct SendBook {
    marked: HashMap<PanelId, Vec<Record>>,
    unmarked: HashMap<PanelId, Vec<Unmarked>>,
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
            .push(Unmarked { kind, end });
    }

    /// A hook of `panel`'s claude fired once its input up to `entered` was
    /// written: it settles the unmarked sends entered before it. Returns the
    /// kind of the one whose Enter was the last written, which is the line a
    /// submit naming no send submitted; any later line, the user's own
    /// included, is not that send's. An unknown `entered` settles none.
    pub(super) fn hook(&mut self, panel: PanelId, entered: Option<u64>) -> Option<Submission> {
        let entered = entered?;
        let sends = self.unmarked.get_mut(&panel)?;
        let last = sends.iter().find(|u| u.end == entered).map(|u| u.kind);
        sends.retain(|u| u.end > entered);
        if sends.is_empty() {
            self.unmarked.remove(&panel);
        }
        last
    }

    /// Drop the sends of `panel` a Stop reports claude took (`taken`), and
    /// say whether one submitted is left: claude runs it as a turn to come.
    pub(super) fn take_reported(&mut self, panel: PanelId, taken: &[SendId]) -> bool {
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

    /// A hook is an unmarked send's when that send's Enter is the last
    /// written before it fired, and settles every one entered before it;
    /// one that fired before an Enter, or at no known offset, leaves it.
    #[test]
    fn a_hook_is_the_unmarked_send_entered_last_before_it_and_settles_the_rest() {
        let (mut book, panel) = (SendBook::default(), PanelId::new());
        book.unmarked(panel, Work, 10);
        book.unmarked(panel, Unwatched, 20);
        assert_eq!(book.hook(panel, None), None);
        assert_eq!(book.hook(panel, Some(9)), None);
        assert_eq!(book.hook(panel, Some(20)), Some(Unwatched));
        assert_eq!(book.hook(panel, Some(10)), None);
        assert_eq!(book.hook(panel, Some(20)), None);
    }

    /// An unmarked send whose line fired no hook is not the send of a line
    /// entered after it: the hook of that line settles it.
    #[test]
    fn a_later_lines_hook_settles_an_unmarked_send_it_is_not() {
        let (mut book, panel) = (SendBook::default(), PanelId::new());
        book.unmarked(panel, Unwatched, 10);
        assert_eq!(book.hook(panel, Some(13)), None);
        book.unmarked(panel, Unwatched, 20);
        assert_eq!(book.hook(panel, Some(20)), Some(Unwatched));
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
