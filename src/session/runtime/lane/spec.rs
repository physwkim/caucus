//! The lane rules as a reference model, and generated event sequences that
//! must keep every rule and agree with it.
//!
//! The model is written as "find the next action, then apply it", from the
//! module docs, not from [`step`]'s code. The checker derives what it checks
//! from the writes and answers alone, with its own idea of the input line.

use super::*;
use proptest::prelude::*;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default)]
struct Model {
    enter: Option<MEnter>,
    line: MLine,
    pending: VecDeque<MItem>,
    /// When the local command caucus submitted to a claude started.
    command: Option<Instant>,
}

#[derive(Debug, Clone)]
struct MEnter {
    id: InputId,
    due: Instant,
    local: bool,
    marker: Option<SendId>,
    chooser: bool,
}

/// The line besides an owed paste: empty or the user's.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum MLine {
    #[default]
    Empty,
    User,
}

#[derive(Debug, Clone)]
enum MItem {
    Send(Send, Instant),
    Key(InputId, Vec<u8>),
}

/// A write, in the terms the model and [`step`] are compared in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MWrite {
    input: Option<InputId>,
    what: What,
    opens: Option<Submission>,
    took: Vec<SendId>,
    marker: Option<SendId>,
    /// The paste whose Enter was owed went unsubmitted, with its marker.
    dropped: Option<Option<SendId>>,
    done: Vec<(InputId, Kind)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum What {
    Text,
    Enter,
    Key,
    Interrupt,
    Pick,
    User,
    Paste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Submitted,
    Written,
    Unsubmitted,
    Refused,
    TimedOut,
    Interrupted,
    Lost,
}

fn kind(answer: &Answer) -> Kind {
    match answer {
        Answer::Submitted => Kind::Submitted,
        Answer::Written => Kind::Written,
        Answer::Unsubmitted(_) => Kind::Unsubmitted,
        Answer::Refused { .. } => Kind::Refused,
        Answer::TimedOut(_) => Kind::TimedOut,
        Answer::Interrupted(_) => Kind::Interrupted,
        Answer::Lost(_) => Kind::Lost,
    }
}

/// What a `\r` opens, takes and settles.
type Pressed = (Option<Submission>, Vec<SendId>, Vec<(InputId, Kind)>);
/// What a key that takes the line drops and settles.
type Taken = (Option<Option<SendId>>, Vec<(InputId, Kind)>);

enum Action {
    Enter,
    GiveUp,
    Key,
    Write,
    Refuse,
    TimeOut,
}

fn holds(cond: &SendCondition, view: &View) -> bool {
    let states = match &cond.states {
        None => true,
        Some(states) => states.contains(&view.state),
    };
    let role = match &cond.role {
        None => true,
        Some(role) => *role == view.role,
    };
    states && role
}

fn is_slash(text: &str) -> bool {
    let Some(word) = text.split_whitespace().next() else {
        return false;
    };
    let mut chars = word.chars();
    chars.next() == Some('/') && chars.clone().next().is_some() && !chars.any(|c| c == '/')
}

fn kept_as_prompt(text: &str) -> bool {
    let line = text.trim_start();
    !(line.is_empty() || line.starts_with('!') || is_slash(text))
}

/// What a key does, for the keys the generator makes.
#[derive(PartialEq)]
enum KeyIs {
    Enter,
    CtrlC,
    Esc,
    Types,
    Nothing,
}

fn key_is(bytes: &[u8]) -> KeyIs {
    if bytes.contains(&0x03) {
        KeyIs::CtrlC
    } else if bytes == b"\r" {
        KeyIs::Enter
    } else if bytes == b"\x1b" {
        KeyIs::Esc
    } else if bytes.is_empty() {
        KeyIs::Nothing
    } else {
        KeyIs::Types
    }
}

impl Model {
    fn next(&self, now: Instant, view: &View) -> Option<Action> {
        if let Some(enter) = &self.enter {
            if now < enter.due {
                return None;
            }
            if view.chooser == enter.chooser {
                return Some(Action::Enter);
            }
            // Only a paste to a chooser that went is given up.
            return (enter.chooser && now >= enter.due + ENTER_HOLD_LIMIT)
                .then_some(Action::GiveUp);
        }
        match self.pending.front()? {
            MItem::Key(..) => Some(Action::Key),
            MItem::Send(send, at) => {
                let can_type = view.bracketed || !(view.starting || view.claude && send.enter);
                if !can_type {
                    return if send.now_only {
                        Some(Action::Refuse)
                    } else if now.duration_since(*at) >= START_LIMIT {
                        Some(Action::TimeOut)
                    } else {
                        None
                    };
                }
                let cond_fails = send.condition.as_ref().is_some_and(|c| !holds(c, view));
                let not_ready = send.envelope && !view.envelope_ready;
                let slash_unsent = view.claude && !send.enter && is_slash(&send.text);
                let slash_busy = view.claude
                    && send.enter
                    && is_slash(&send.text)
                    && (!view.idle || self.command.is_some() || view.chooser);
                if cond_fails || not_ready || slash_unsent || slash_busy {
                    Some(Action::Refuse)
                } else if view.composing {
                    send.now_only.then_some(Action::Refuse)
                } else {
                    Some(Action::Write)
                }
            }
        }
    }

    /// One step; `fired` is when a hook `event` fired.
    fn step(
        &mut self,
        event: Event,
        now: Instant,
        view: &View,
        fired: Option<Instant>,
    ) -> (Vec<MWrite>, Vec<(InputId, Kind)>) {
        let mut writes = Vec::new();
        let mut answers = Vec::new();
        let gone = view.presence != Presence::Live;
        if gone || matches!(event, Event::Broken { .. } | Event::Shutdown) {
            if let Some(id) = event.id() {
                answers.push((id, Kind::Lost));
            }
            if let Some(enter) = self.enter.take() {
                answers.push((enter.id, Kind::Lost));
            }
            for item in self.pending.drain(..) {
                let id = match item {
                    MItem::Send(send, _) => send.id,
                    MItem::Key(id, _) => id,
                };
                answers.push((id, Kind::Lost));
            }
            self.line = MLine::Empty;
            self.command = None;
            return (writes, answers);
        }
        self.command = self.command.filter(|since| now < *since + COMMAND_LIMIT);
        let clear = self.enter.is_none() && self.pending.is_empty();
        match event {
            Event::Send(send) if send.now_only && !clear => answers.push((send.id, Kind::Refused)),
            Event::Send(send) => self.pending.push_back(MItem::Send(send, now)),
            Event::Key { id, bytes, .. } if view.chooser => {
                self.key(Some(id), &bytes, What::Key, (now, view), &mut writes)
            }
            Event::Key { id, now_only, .. } if now_only && !clear => {
                answers.push((id, Kind::Refused))
            }
            Event::Key { id, bytes, .. } => self.pending.push_back(MItem::Key(id, bytes)),
            Event::Interrupt { id } => {
                let (dropped, mut done) = self.ctrl_c();
                done.push((id, Kind::Written));
                writes.push(MWrite {
                    input: Some(id),
                    what: What::Interrupt,
                    opens: None,
                    took: Vec::new(),
                    marker: None,
                    dropped,
                    done,
                });
            }
            Event::Pick { id, .. } => writes.push(MWrite {
                input: Some(id),
                what: What::Pick,
                opens: None,
                took: Vec::new(),
                marker: None,
                dropped: None,
                done: vec![(id, Kind::Written)],
            }),
            Event::User { bytes } => self.key(None, &bytes, What::User, (now, view), &mut writes),
            Event::Paste { text } if !view.bracketed => {
                let text = if view.claude {
                    crate::signal::escape_markers(&text).into_owned()
                } else {
                    text
                };
                // Keys: each `\r` alone, and the text between.
                let mut run = Vec::new();
                for &byte in text.as_bytes() {
                    if byte != b'\r' {
                        run.push(byte);
                        continue;
                    }
                    if !run.is_empty() {
                        let typed = std::mem::take(&mut run);
                        self.key(None, &typed, What::Paste, (now, view), &mut writes);
                    }
                    self.key(None, b"\r", What::Paste, (now, view), &mut writes);
                }
                if !run.is_empty() {
                    self.key(None, &run, What::Paste, (now, view), &mut writes);
                }
            }
            Event::Paste { text } => {
                let (dropped, done) = if text.is_empty() {
                    (None, Vec::new())
                } else {
                    self.take_line(view)
                };
                writes.push(MWrite {
                    input: None,
                    what: What::Paste,
                    opens: None,
                    took: Vec::new(),
                    marker: None,
                    dropped,
                    done,
                });
            }
            Event::Hook { submitted, .. } => {
                if self
                    .command
                    .is_some_and(|since| fired.is_some_and(|fired| fired > since))
                {
                    self.command = None;
                }
                if let Some(enter) = &self.enter
                    && enter.marker.is_some_and(|m| submitted.contains(&m))
                {
                    answers.push((enter.id, Kind::Submitted));
                    self.enter = None;
                    self.line = MLine::Empty;
                }
            }
            Event::Tick | Event::Broken { .. } | Event::Shutdown => {}
        }
        while let Some(action) = self.next(now, view) {
            self.apply(action, now, view, &mut writes, &mut answers);
        }
        (writes, answers)
    }

    fn apply(
        &mut self,
        action: Action,
        now: Instant,
        view: &View,
        writes: &mut Vec<MWrite>,
        answers: &mut Vec<(InputId, Kind)>,
    ) {
        match action {
            Action::Enter => {
                let enter = self.enter.take().expect("an Enter is owed");
                if !enter.chooser {
                    self.line = MLine::Empty;
                }
                if enter.local && view.claude {
                    self.command = Some(now);
                }
                writes.push(MWrite {
                    input: Some(enter.id),
                    what: What::Enter,
                    opens: None,
                    took: enter.marker.into_iter().collect(),
                    marker: None,
                    dropped: None,
                    done: vec![(enter.id, Kind::Submitted)],
                });
            }
            Action::GiveUp => {
                let enter = self.enter.take().expect("an Enter is owed");
                answers.push((enter.id, Kind::Unsubmitted));
            }
            Action::Key => {
                let Some(MItem::Key(id, bytes)) = self.pending.pop_front() else {
                    unreachable!("the head is a key");
                };
                self.key(Some(id), &bytes, What::Key, (now, view), writes);
            }
            Action::Refuse | Action::TimeOut => {
                let Some(MItem::Send(send, _)) = self.pending.pop_front() else {
                    unreachable!("the head is a send");
                };
                let kind = match action {
                    Action::Refuse => Kind::Refused,
                    _ => Kind::TimedOut,
                };
                answers.push((send.id, kind));
            }
            Action::Write => {
                let Some(MItem::Send(send, _)) = self.pending.pop_front() else {
                    unreachable!("the head is a send");
                };
                self.write(send, now, view, writes);
            }
        }
    }

    fn write(&mut self, send: Send, now: Instant, view: &View, writes: &mut Vec<MWrite>) {
        let id = send.id;
        if send.text.is_empty() {
            if !send.enter {
                writes.push(MWrite {
                    input: Some(id),
                    what: What::Text,
                    opens: None,
                    took: Vec::new(),
                    marker: None,
                    dropped: None,
                    done: vec![(id, Kind::Written)],
                });
                return;
            }
            let (opens, took, mut done) = self.press_enter(now, view, send.kind);
            done.push((id, Kind::Submitted));
            writes.push(MWrite {
                input: Some(id),
                what: What::Text,
                opens,
                took,
                marker: None,
                dropped: None,
                done,
            });
            return;
        }
        let command = classify_local_slash_command(&send.text);
        let local = command == Some(LocalCommandKind::HookClosed)
            && !view.chooser
            && self.line == MLine::Empty;
        let marker = (send.enter && view.claude && kept_as_prompt(&send.text) && !view.chooser)
            .then_some(view.fresh);
        let mut write = MWrite {
            input: Some(id),
            what: What::Text,
            opens: None,
            took: Vec::new(),
            marker,
            dropped: None,
            done: Vec::new(),
        };
        if send.enter && view.bracketed {
            let line = match marker {
                Some(m) => crate::signal::marked(&send.text, m),
                None if view.claude => crate::signal::escape_markers(&send.text).into_owned(),
                None => send.text.clone(),
            };
            self.enter = Some(MEnter {
                id,
                due: now + submit_delay_for(line.len()),
                local,
                marker,
                chooser: view.chooser,
            });
        } else if send.enter {
            write.took.extend(marker);
            if !view.chooser {
                self.line = MLine::Empty;
            }
            if local && view.claude {
                self.command = Some(now);
            }
            write.done.push((id, Kind::Submitted));
        } else {
            // Handed to the user.
            if !view.chooser {
                self.line = MLine::User;
            }
            write.done.push((id, Kind::Written));
        }
        writes.push(write);
    }

    /// A `\r` of `kind` that is not a send's own: the turn it opens, the
    /// marked sends it takes, and what it settles. On the line of an owed
    /// paste it is that paste's Enter, and runs the hook-closed local
    /// command it submits to a claude.
    fn press_enter(&mut self, now: Instant, view: &View, kind: Submission) -> Pressed {
        let mut done = Vec::new();
        if view.chooser {
            if self.enter.as_ref().is_some_and(|e| e.chooser) {
                done.push((self.enter.take().expect("checked").id, Kind::Submitted));
            }
            return (None, Vec::new(), done);
        }
        let line = std::mem::take(&mut self.line);
        if self.enter.as_ref().is_some_and(|e| !e.chooser) {
            let enter = self.enter.take().expect("checked");
            done.push((enter.id, Kind::Submitted));
            if enter.local && view.claude {
                self.command = Some(now);
            }
            return (None, enter.marker.into_iter().collect(), done);
        }
        let opens = (line == MLine::User).then_some(kind);
        (opens, Vec::new(), done)
    }

    /// A key or paste of the user's reaches the line: it is theirs, and the
    /// send whose paste it held is not submitted. Onto a chooser it answers
    /// the chooser.
    fn take_line(&mut self, view: &View) -> Taken {
        if view.chooser {
            return (None, Vec::new());
        }
        self.line = MLine::User;
        match self.enter.take_if(|e| !e.chooser) {
            Some(enter) => (Some(enter.marker), vec![(enter.id, Kind::Unsubmitted)]),
            None => (None, Vec::new()),
        }
    }

    fn ctrl_c(&mut self) -> Taken {
        self.line = MLine::Empty;
        self.command = None;
        match self.enter.take() {
            Some(enter) => (Some(enter.marker), vec![(enter.id, Kind::Interrupted)]),
            None => (None, Vec::new()),
        }
    }

    fn key(
        &mut self,
        id: Option<InputId>,
        bytes: &[u8],
        what: What,
        (now, view): (Instant, &View),
        writes: &mut Vec<MWrite>,
    ) {
        let ((opens, took), (dropped, mut done)) = match key_is(bytes) {
            KeyIs::CtrlC => ((None, Vec::new()), self.ctrl_c()),
            KeyIs::Enter => {
                let (opens, took, done) = self.press_enter(now, view, Submission::Work);
                ((opens, took), (None, done))
            }
            KeyIs::Types => ((None, Vec::new()), self.take_line(view)),
            KeyIs::Esc => {
                self.command = None;
                ((None, Vec::new()), self.take_line(view))
            }
            KeyIs::Nothing => ((None, Vec::new()), (None, Vec::new())),
        };
        done.extend(id.map(|id| (id, Kind::Written)));
        writes.push(MWrite {
            input: id,
            what,
            opens,
            took,
            marker: None,
            dropped,
            done,
        });
    }
}

const TEXTS: &[&str] = &[
    "",
    "fix the bug",
    "/compact",
    "/clear",
    "/model",
    "/init",
    "/home/me/notes.txt explain",
    "!ls",
    "two\nlines",
    "esc \x1b[201~ inside",
];
/// What the user pastes: keys without paste mode, so `\r` submits.
const PASTES: &[&str] = &[
    "",
    "fix it",
    "two\nlines",
    "go\r",
    "first\rsecond\r",
    "\r",
    "/compact\r",
    "esc \x1b[201~ inside",
];
/// Keys of every class: Enter, Ctrl-C, Esc, text, history recall, Ctrl-U,
/// Delete and Forward Delete, cursor moves, Page Up, Tab, and the keys that
/// add a line.
const KEYS: &[&[u8]] = &[
    b"\r", b"a", b"\x03", b"\x1b[A", b"\x1b[B", b"\x15", b"\x1b[5~", b"\x1b", b"\n", b"\x1b\r",
    b"\x7f", b"\x1b[3~", b"\x1b[D", b"\x1bOC", b"\t",
];
const ADVANCES_MS: &[u64] = &[0, 50, 150, 3_000, 130_000, 700_000];

/// How long before it comes a hook fired: within a step, across one, across
/// several.
const FIRED_AGO_MS: &[u64] = &[0, 1, 100, 4_000, 200_000];

fn condition(index: u8) -> Option<SendCondition> {
    let states = |s: &[&str]| SendCondition {
        states: Some(s.iter().map(|s| s.to_string()).collect()),
        role: None,
    };
    let role = |r: &str| SendCondition {
        states: None,
        role: Some(r.to_owned()),
    };
    match index {
        0 => None,
        1 => Some(states(&["idle"])),
        2 => Some(states(&["idle", "working"])),
        3 => Some(role("worker")),
        _ => Some(role("reviewer")),
    }
}

#[derive(Debug, Clone)]
enum Gen {
    Send {
        text: usize,
        enter: bool,
        cond: u8,
        envelope: bool,
        now_only: bool,
    },
    Key {
        key: usize,
        now_only: bool,
    },
    Interrupt,
    Pick,
    User {
        key: usize,
    },
    Paste {
        text: usize,
    },
    /// A hook: a submit naming the owed send (0), naming an earlier paste,
    /// late (1), or naming another send (2); or a hook naming none, a Stop
    /// or a lifecycle hook (3). Any hook may never come. It fired `ago` an
    /// index of [`FIRED_AGO_MS`] before it came, or at a point its host
    /// cannot tell: before or after a `\r` written meanwhile.
    Hook {
        which: u8,
        ago: Option<usize>,
    },
    Tick,
}

#[derive(Debug, Clone)]
struct GenStep {
    advance: usize,
    event: Gen,
    start: bool,
    idle: bool,
    /// The user typed into the panel within the compose grace.
    composing: bool,
    /// Paste mode off for this step, even on a claude.
    plain: bool,
    chooser: bool,
    ready: bool,
    exit: bool,
}

fn gen_event() -> impl Strategy<Value = Gen> {
    prop_oneof![
        5 => (
            0..TEXTS.len(),
            prop::bool::weighted(0.8),
            0u8..5,
            prop::bool::weighted(0.15),
            prop::bool::weighted(0.2),
        )
            .prop_map(|(text, enter, cond, envelope, now_only)| Gen::Send {
                text,
                enter,
                cond,
                envelope,
                now_only,
            }),
        2 => (0..KEYS.len(), prop::bool::weighted(0.2))
            .prop_map(|(key, now_only)| Gen::Key { key, now_only }),
        1 => Just(Gen::Interrupt),
        1 => Just(Gen::Pick),
        2 => (0..KEYS.len()).prop_map(|key| Gen::User { key }),
        2 => (0..PASTES.len()).prop_map(|text| Gen::Paste { text }),
        2 => (0u8..4, prop::option::of(0..FIRED_AGO_MS.len()))
            .prop_map(|(which, ago)| Gen::Hook { which, ago }),
        4 => Just(Gen::Tick),
    ]
}

fn gen_step() -> impl Strategy<Value = GenStep> {
    (
        0..ADVANCES_MS.len(),
        gen_event(),
        prop::bool::weighted(0.3),
        prop::bool::weighted(0.5),
        prop::bool::weighted(0.2),
        prop::bool::weighted(0.15),
        prop::bool::weighted(0.25),
        prop::bool::weighted(0.7),
        prop::bool::weighted(0.02),
    )
        .prop_map(
            |(advance, event, start, idle, composing, plain, chooser, ready, exit)| GenStep {
                advance,
                event,
                start,
                idle,
                composing,
                plain,
                chooser,
                ready,
                exit,
            },
        )
}

/// What the checker knows of an accepted input.
struct Info {
    at: Instant,
    send: Option<(String, bool)>,
    immediate: bool,
}

/// One step: its event, the view and time it ran with, and what it gave.
struct Seen<'a> {
    event: &'a Event,
    view: &'a View,
    now: Instant,
    writes: &'a [Write],
    answers: &'a [(InputId, Answer)],
    accepted: Option<InputId>,
    /// The lane's local command before the step and after it.
    command: (Option<Instant>, Option<Instant>),
    /// When a hook event fired.
    fired: Option<Instant>,
}

/// A send's text, as written.
#[derive(Clone, Copy)]
struct Pasted {
    at: Instant,
    marker: Option<SendId>,
    /// Written to a chooser, as its answer, not to the input line.
    chooser: bool,
}

/// The rules, checked from the writes and answers of each step.
struct Checker {
    claude: bool,
    inputs: HashMap<InputId, Info>,
    answered: HashMap<InputId, Kind>,
    written: HashSet<InputId>,
    pasted: HashMap<InputId, Pasted>,
    last_queued: Option<InputId>,
    /// The send whose paste is written and whose Enter is owed.
    owed: Option<InputId>,
    /// The send whose text is on the input line, not submitted.
    ours: Option<InputId>,
    /// The line holds something.
    nonempty: bool,
}

impl Checker {
    fn what(&self, write: &Write, event: &Event) -> What {
        let Some(id) = write.input else {
            return match event {
                Event::Paste { .. } => What::Paste,
                _ => What::User,
            };
        };
        match &self.inputs[&id].send {
            Some((text, _)) if !text.is_empty() && write.bytes == b"\r" => What::Enter,
            Some(_) => What::Text,
            None if matches!(event, Event::Interrupt { .. }) && write.input == event.id() => {
                What::Interrupt
            }
            None if matches!(event, Event::Pick { .. }) && write.input == event.id() => What::Pick,
            None => What::Key,
        }
    }

    fn answer(&mut self, id: InputId, answer: Kind) -> Result<(), TestCaseError> {
        prop_assert!(
            self.answered.insert(id, answer).is_none(),
            "input {id} answered twice"
        );
        if self.owed == Some(id) {
            self.owed = None;
        }
        let info = &self.inputs[&id];
        if matches!(answer, Kind::Submitted | Kind::Written) {
            prop_assert!(
                self.written.contains(&id),
                "input {id} answered ok unwritten"
            );
            let enter = info.send.as_ref().is_some_and(|(_, enter)| *enter);
            prop_assert_eq!(answer == Kind::Submitted, enter, "input {}", id);
        }
        Ok(())
    }

    /// Caucus never leaves its text in the input: text it wrote to the line
    /// and did not submit is the paste whose Enter is owed.
    fn nothing_left(&self) -> Result<(), TestCaseError> {
        if let Some(ours) = self.ours {
            prop_assert_eq!(
                self.owed,
                Some(ours),
                "text of {} left in the input with no Enter owed",
                ours
            );
        }
        Ok(())
    }

    fn check(&mut self, seen: &Seen, model: &Model) -> Result<(), TestCaseError> {
        let Seen {
            event,
            view,
            now,
            writes,
            answers,
            accepted,
            command: (command_before, command_after),
            fired,
        } = *seen;
        // A local command runs until a hook of its claude, a written Esc or
        // Ctrl-C, its time limit, or its panel going.
        let mut command = match event {
            _ if view.presence != Presence::Live => None,
            Event::Broken { .. } | Event::Shutdown => None,
            Event::Interrupt { .. } => None,
            // Only a hook fired after the command's `\r` ends it.
            Event::Hook { .. }
                if fired.is_some_and(|fired| command_before.is_some_and(|since| fired > since)) =>
            {
                None
            }
            _ => command_before.filter(|since| now < *since + COMMAND_LIMIT),
        };
        // Whether any write submitted the line yet in this step, and whether
        // one submitted a hook-closed command caucus wrote to a claude.
        let (mut submitted, mut may_start) = (false, false);
        // The input goes with its panel.
        if matches!(event, Event::Broken { .. } | Event::Shutdown)
            || view.presence != Presence::Live
        {
            (self.ours, self.nonempty) = (None, false);
        }
        // A hook submitted the paste whose Enter is owed before anything this
        // step writes.
        if let Event::Hook {
            submitted: sends, ..
        } = event
            && let Some(owed) = self.owed
            && self.pasted[&owed]
                .marker
                .is_some_and(|m| sends.contains(&m))
            && self.ours == Some(owed)
        {
            self.ours = None;
            self.nonempty = false;
        }
        // Answers given without a write come first: each settles what it
        // answers before anything after it in the step is written.
        for (id, answer) in answers {
            let answer = kind(answer);
            self.answer(*id, answer)?;
            match answer {
                Kind::TimedOut => {
                    let waited = now.duration_since(self.inputs[id].at);
                    prop_assert!(waited >= START_LIMIT, "{id} timed out after {waited:?}");
                    prop_assert!(!view.bracketed, "{id} timed out on a started panel");
                }
                Kind::Unsubmitted => {
                    let pasted = self.pasted[id];
                    prop_assert!(pasted.chooser, "{id}: an Enter on the input line given up");
                    prop_assert!(now >= pasted.at + ENTER_HOLD_LIMIT, "{id} given up early");
                }
                Kind::Interrupted => {
                    return Err(TestCaseError::fail(format!(
                        "{id} interrupted with no Ctrl-C written"
                    )));
                }
                Kind::Submitted => {
                    let by_hook = matches!(event, Event::Hook { .. });
                    prop_assert!(by_hook, "{id} submitted outside a write or hook");
                }
                _ => {}
            }
        }
        self.nothing_left()?;
        for write in writes {
            let what = self.what(write, event);
            let nonempty_before = self.nonempty;
            let ours_before = self.ours;
            let owed_before = self.owed;
            if let Some(id) = write.input
                && self.written.insert(id)
                && !self.inputs[&id].immediate
            {
                prop_assert!(
                    self.last_queued.is_none_or(|last| id > last),
                    "input {id} written out of order"
                );
                self.last_queued = Some(id);
            }
            let marker = write.notes.iter().find_map(|note| match note {
                Note::Line { send, .. } => *send,
                _ => None,
            });
            // A send typed with its `\r` submits its own text.
            let own_text = what == What::Text
                && write.input.is_some_and(|id| {
                    self.inputs[&id]
                        .send
                        .as_ref()
                        .is_some_and(|(text, _)| !text.is_empty())
                });
            if write
                .notes
                .iter()
                .any(|note| matches!(note, Note::Submit { opens: Some(_), .. }))
            {
                prop_assert!(submits(write, what), "opened a turn without an Enter");
                prop_assert!(!view.chooser, "opened a turn for an answer to a chooser");
                prop_assert!(nonempty_before, "opened a turn for an empty line");
            }
            // A `\r` names as submitted only its own send's marker, or that
            // of the paste whose Enter it is.
            let owed_marker = owed_before.and_then(|id| self.pasted[&id].marker);
            for note in &write.notes {
                match note {
                    Note::Submit { sends, .. } => {
                        for send in sends {
                            let own = own_text && marker == Some(*send);
                            prop_assert!(
                                own || owed_marker == Some(*send),
                                "a \\r named {send:?}, a marker the line may not hold as written"
                            );
                        }
                    }
                    Note::Dropped { send } => {
                        prop_assert!(owed_before.is_some(), "dropped with no Enter owed");
                        prop_assert_eq!(owed_marker, *send, "dropped another marker");
                        let takes = matches!(what, What::Key | What::User | What::Paste)
                            && !submits(write, what);
                        prop_assert!(takes || what == What::Interrupt, "dropped by {what:?}");
                    }
                    _ => {}
                }
            }
            if submits(write, what) && !view.chooser {
                // A send with text submits its own; any other `\r` the line's.
                let line = if own_text { write.input } else { ours_before };
                let runs = line
                    .and_then(|id| self.inputs[&id].send.as_ref())
                    .is_some_and(|(text, _)| {
                        classify_local_slash_command(text) == Some(LocalCommandKind::HookClosed)
                    });
                // Caucus tracks the command only on a claude, whose hooks end it.
                may_start |= runs && view.claude;
            }
            match what {
                What::Text => {
                    let id = write.input.expect("a send");
                    let (text, enter) = self.inputs[&id].send.clone().expect("a send");
                    prop_assert!(!view.composing, "{id} written while the user types");
                    prop_assert!(
                        !self.claude || enter || !slash_line(&text),
                        "slash command {id} written to a claude without its Enter"
                    );
                    if self.claude && enter && slash_line(&text) {
                        prop_assert!(
                            view.idle && !view.chooser,
                            "slash command written to a busy claude"
                        );
                        prop_assert!(
                            submitted || command.is_none(),
                            "slash command written while a local command runs"
                        );
                    }
                    if marker.is_some() {
                        prop_assert!(!view.chooser && enter && self.claude);
                    }
                    if let Some(owed) = self.owed {
                        return Err(TestCaseError::fail(format!(
                            "text of {id} written while the Enter of {owed} is owed"
                        )));
                    }
                    if !text.is_empty() {
                        self.pasted.insert(
                            id,
                            Pasted {
                                at: now,
                                marker,
                                chooser: view.chooser,
                            },
                        );
                    }
                    if enter && !text.is_empty() && !write.bytes.ends_with(b"\r") {
                        self.owed = Some(id);
                    }
                    if !view.chooser && !text.is_empty() {
                        if write.bytes.ends_with(b"\r") {
                            (self.ours, self.nonempty) = (None, false);
                        } else if enter {
                            (self.ours, self.nonempty) = (Some(id), true);
                        } else {
                            // Handed to the user.
                            (self.ours, self.nonempty) = (None, true);
                        }
                    } else if !view.chooser && write.bytes.ends_with(b"\r") {
                        (self.ours, self.nonempty) = (None, false);
                    }
                }
                What::Enter => {
                    let id = write.input.expect("a send");
                    let pasted = self.pasted[&id];
                    prop_assert!(
                        now >= pasted.at + SUBMIT_DELAY_BASE,
                        "Enter of {id} before due"
                    );
                    prop_assert_eq!(
                        view.chooser,
                        pasted.chooser,
                        "Enter of {} onto another screen than its paste's",
                        id
                    );
                    if !view.chooser {
                        prop_assert!(self.ours.is_none_or(|o| o == id), "Enter shared");
                        (self.ours, self.nonempty) = (None, false);
                    }
                }
                What::Interrupt => {
                    (self.ours, self.nonempty) = (None, false);
                    command = None;
                }
                What::Pick => {}
                What::Key | What::User | What::Paste => {
                    let bracketed_paste = what == What::Paste && view.bracketed;
                    match key_is(&write.bytes) {
                        _ if bracketed_paste => {
                            if write.bytes.len() > 12 && !view.chooser {
                                (self.ours, self.nonempty) = (None, true);
                            }
                        }
                        KeyIs::CtrlC => {
                            (self.ours, self.nonempty) = (None, false);
                            command = None;
                        }
                        KeyIs::Enter if !view.chooser => {
                            (self.ours, self.nonempty) = (None, false);
                        }
                        KeyIs::Esc | KeyIs::Types if !view.chooser => {
                            (self.ours, self.nonempty) = (None, true);
                        }
                        _ => {}
                    }
                    if key_is(&write.bytes) == KeyIs::Esc {
                        command = None;
                    }
                }
            }
            for (id, answer) in &write.done {
                let answer = kind(answer);
                match answer {
                    // The user took the line holding its paste.
                    Kind::Unsubmitted => {
                        prop_assert_eq!(owed_before, Some(*id), "{} unsubmitted, not owed", id);
                        prop_assert!(!view.chooser && !self.pasted[id].chooser);
                        prop_assert!(
                            matches!(what, What::Key | What::User | What::Paste),
                            "{id} unsubmitted by {what:?}"
                        );
                    }
                    Kind::Interrupted => {
                        prop_assert_eq!(owed_before, Some(*id), "{} interrupted, not owed", id);
                        prop_assert!(
                            what == What::Interrupt || key_is(&write.bytes) == KeyIs::CtrlC,
                            "{id} interrupted by {what:?}"
                        );
                    }
                    _ => {}
                }
                self.answer(*id, answer)?;
            }
            self.nothing_left()?;
            submitted |= submits(write, what);
        }
        let started = command_after == Some(now) && command_after != command;
        prop_assert!(
            command_after == command || started && may_start,
            "local command {:?} -> {:?} by {:?}",
            command_before,
            command_after,
            event
        );
        prop_assert!(
            command_after.is_none_or(|since| now < since + COMMAND_LIMIT),
            "a local command ran past its limit"
        );
        if let Some(id) = accepted
            && self.inputs[&id].immediate
        {
            prop_assert!(
                self.written.contains(&id) || self.answered.contains_key(&id),
                "immediate input {id} not written at once"
            );
        }
        // Once started, nothing but an owed Enter, or a send while the user
        // types, waits.
        if model.enter.is_none()
            && let Some(head) = model.pending.front()
        {
            let MItem::Send(send, _) = head else {
                return Err(TestCaseError::fail("a key waits with no Enter owed"));
            };
            prop_assert!(
                view.composing || !view.bracketed && (view.starting || view.claude && send.enter),
                "send {} waits on a started panel",
                send.id
            );
        }
        Ok(())
    }
}

/// Whether `write` ends in the `\r` that submits the line.
fn submits(write: &Write, what: What) -> bool {
    write.bytes == b"\r" || what == What::Text && write.bytes.ends_with(b"\r")
}

fn normalize(checker: &Checker, writes: &[Write], event: &Event) -> Vec<MWrite> {
    writes
        .iter()
        .map(|write| MWrite {
            input: write.input,
            what: checker.what(write, event),
            opens: write.notes.iter().find_map(|note| match note {
                Note::Submit { opens, .. } => *opens,
                _ => None,
            }),
            took: write
                .notes
                .iter()
                .flat_map(|note| match note {
                    Note::Submit { sends, .. } => sends.clone(),
                    _ => Vec::new(),
                })
                .collect(),
            marker: write.notes.iter().find_map(|note| match note {
                Note::Line { send, .. } => *send,
                _ => None,
            }),
            dropped: write.notes.iter().find_map(|note| match note {
                Note::Dropped { send } => Some(*send),
                _ => None,
            }),
            done: write.done.iter().map(|(id, a)| (*id, kind(a))).collect(),
        })
        .collect()
}

fn run(claude: bool, paste_mode: bool, steps: &[GenStep]) -> Result<(), TestCaseError> {
    let panel = PanelId::new();
    let mut now = Instant::now();
    let (mut started, mut exited) = (false, false);
    let mut lane = Lane::default();
    let mut model = Model::default();
    // The panel's host: the input offset past what the lane wrote, and the
    // offset past each write holding a `\r`, with when it was written.
    let mut written: u64 = 0;
    let mut enters: Vec<(u64, Instant)> = Vec::new();
    let mut next_id: InputId = 0;
    let mut checker = Checker {
        claude,
        inputs: HashMap::new(),
        answered: HashMap::new(),
        written: HashSet::new(),
        pasted: HashMap::new(),
        last_queued: None,
        owed: None,
        ours: None,
        nonempty: false,
    };
    for step_gen in steps {
        now += Duration::from_millis(ADVANCES_MS[step_gen.advance]);
        started |= step_gen.start;
        exited |= step_gen.exit;
        let chooser = step_gen.chooser;
        let state = if !started {
            "spawning"
        } else if chooser {
            "awaiting_selection"
        } else if step_gen.idle {
            "idle"
        } else {
            "working"
        };
        let view = View {
            panel,
            written,
            presence: if exited {
                Presence::Exited
            } else {
                Presence::Live
            },
            starting: !started,
            bracketed: started && (claude || paste_mode) && !step_gen.plain,
            claude,
            idle: started && step_gen.idle,
            composing: step_gen.composing,
            chooser,
            state: state.to_owned(),
            role: "worker".to_owned(),
            envelope_ready: step_gen.ready,
            fresh: SendId::new(),
        };
        let mut id = || {
            next_id += 1;
            next_id
        };
        let fired = match step_gen.event {
            Gen::Hook { ago, .. } => {
                ago.and_then(|ago| now.checked_sub(Duration::from_millis(FIRED_AGO_MS[ago])))
            }
            _ => None,
        };
        let event = match &step_gen.event {
            Gen::Send {
                text,
                enter,
                cond,
                envelope,
                now_only,
            } => Event::Send(Send {
                id: id(),
                text: TEXTS[*text].to_owned(),
                enter: *enter,
                condition: condition(*cond),
                envelope: *envelope,
                now_only: *now_only,
                kind: Submission::Work,
            }),
            Gen::Key { key, now_only } => Event::Key {
                id: id(),
                bytes: KEYS[*key].to_vec(),
                now_only: *now_only,
            },
            Gen::Interrupt => Event::Interrupt { id: id() },
            Gen::Pick if chooser => Event::Pick {
                id: id(),
                bytes: b"\x1b[B\r".to_vec(),
            },
            Gen::Pick | Gen::Tick => Event::Tick,
            Gen::User { key } => Event::User {
                bytes: KEYS[*key].to_vec(),
            },
            Gen::Paste { text } => Event::Paste {
                text: PASTES[*text].to_owned(),
            },
            Gen::Hook { which, .. } => {
                let marker = match which {
                    0 => model.enter.as_ref().and_then(|e| e.marker),
                    1 => checker
                        .pasted
                        .iter()
                        .max_by_key(|(id, _)| **id)
                        .and_then(|(_, pasted)| pasted.marker),
                    2 => Some(SendId::new()),
                    _ => None,
                };
                Event::Hook {
                    submitted: marker.into_iter().collect(),
                    entered: fired.map(|fired| {
                        enters
                            .iter()
                            .rev()
                            .find(|&&(_, at)| at < fired)
                            .map_or(0, |&(end, _)| end)
                    }),
                }
            }
        };
        let accepted = event.id();
        if let Some(id) = accepted {
            let immediate = matches!(event, Event::Interrupt { .. } | Event::Pick { .. })
                || matches!(event, Event::Key { .. }) && view.chooser;
            let send = match &event {
                Event::Send(send) => Some((send.text.clone(), send.enter)),
                _ => None,
            };
            checker.inputs.insert(
                id,
                Info {
                    at: now,
                    send,
                    immediate,
                },
            );
        }
        let command_before = lane.command();
        let (next, writes, answers) = step(lane, event.clone(), now, &view);
        lane = next;
        for write in &writes {
            written += write.bytes.len() as u64;
            if write.bytes.contains(&b'\r') {
                enters.push((written, now));
            }
        }
        let (model_writes, mut model_answers) = model.step(event.clone(), now, &view, fired);
        prop_assert_eq!(normalize(&checker, &writes, &event), model_writes);
        let mut lane_answers: Vec<_> = answers.iter().map(|(id, a)| (*id, kind(a))).collect();
        lane_answers.sort();
        model_answers.sort();
        prop_assert_eq!(lane_answers, model_answers);
        prop_assert_eq!(lane.command(), model.command);
        prop_assert!(
            lane.command().is_none() || lane.waits(),
            "a running local command is not ticked to its limit"
        );
        let seen = Seen {
            event: &event,
            view: &view,
            now,
            writes: &writes,
            answers: &answers,
            accepted,
            command: (command_before, lane.command()),
            fired,
        };
        checker.check(&seen, &model)?;
    }
    let view = View {
        panel,
        written,
        presence: Presence::Live,
        starting: false,
        bracketed: true,
        claude,
        idle: true,
        composing: false,
        chooser: false,
        state: "idle".to_owned(),
        role: "worker".to_owned(),
        envelope_ready: true,
        fresh: SendId::new(),
    };
    let command = lane.command();
    let (lane, writes, answers) = step(lane, Event::Shutdown, now, &view);
    prop_assert!(writes.is_empty());
    let seen = Seen {
        event: &Event::Shutdown,
        view: &view,
        now,
        writes: &writes,
        answers: &answers,
        accepted: None,
        command: (command, lane.command()),
        fired: None,
    };
    checker.check(&seen, &Model::default())?;
    for id in checker.inputs.keys() {
        prop_assert!(
            checker.answered.contains_key(id),
            "input {id} never answered"
        );
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_sequence_keeps_the_rules_and_agrees_with_the_model(
        claude in any::<bool>(),
        paste_mode in any::<bool>(),
        steps in prop::collection::vec(gen_step(), 1..48),
    ) {
        run(claude, paste_mode, &steps)?;
    }
}
