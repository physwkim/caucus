//! A panel's input lane: what caucus writes to the panel's PTY, and when.
//!
//! Every input to a panel enters its [`Lane`] as an [`Event`]: a send
//! (`send_keys`, `broadcast`, a task envelope, a round delivery), a
//! `send_key`, `ctrl_c` or `select_option`, the user's keys and paste, a
//! hook of the panel's claude, and the tick that moves time on.
//! [`step`] is the one transition: `step(lane, event, now, view)` returns the
//! next lane, the [`Write`]s to make and the [`Answer`]s to give, from the
//! lane, the event, the time and a [`View`] of the panel the runtime takes
//! just before. It does no I/O. The runtime makes the writes in order and
//! delivers the answers, and writes to a panel's PTY by no other path.
//!
//! # Rules
//!
//! **Ordering.** Writes MUST follow the order inputs were accepted in, with
//! these immediate inputs written in the step that accepts them: the user's
//! own keys and paste; `ctrl_c`, which also gives up an owed Enter
//! ([`Answer::Interrupted`]) and empties the line; `select_option`; and a
//! `send_key` while a chooser or dialog is on screen. They leave the queue
//! as it is. Every other input waits for everything accepted before it. A
//! send that cannot wait (a round delivery) is refused unless it is written
//! in the step that accepts it.
//!
//! **No shared Enter.** Text of a send MUST NOT be written while the Enter of
//! an earlier send is owed, and non-empty text MUST NOT be written onto text
//! caucus wrote and did not submit: a send without Enter, or a paste whose
//! Enter was given up. A send whose turn comes while the line holds such
//! text is refused; an Enter (a bare-Enter send, `send_key("enter")`, the
//! user's) submits that text, Ctrl-C clears it, and any editing key makes it
//! the user's own. The user's own unsubmitted text is the exception: a send
//! waits while the user is typing into the panel ([`View::composing`]) and
//! is then pasted onto it, and what the user types between a paste and its
//! Enter is submitted with it.
//!
//! **Markers.** A `\r` names as submitted ([`Note::Submit`]) only a marker
//! the line holds as it was written: its own send's, or that of the paste
//! whose Enter it is when nothing was typed into the line since. Text left
//! in the input, edited or not, is submitted under its marker only by the
//! submit hook that names it ([`Event::Hook`]).
//!
//! **One answer.** Every input with an id MUST be answered exactly once:
//! [`Answer::Submitted`], `Written`, `Unsubmitted`, `Refused`, `TimedOut`,
//! `Interrupted` or `Lost`. `Submitted` and `Written` are given only with the
//! write that makes them true, or when a submit hook names the send. The
//! user's keys and paste have no id and no one to answer.
//!
//! **Gates at the write.** Every gate is checked when the bytes it guards
//! are about to be written, never when the input is accepted: the agent has
//! started (bracketed paste is on, or for a non-claude without it, the panel
//! has left `spawning`), the send's [`SendCondition`] (at its text and again
//! at its Enter), an envelope's readiness, the slash-command rule, the
//! leftover rule above, the user's typing, and the chooser. A line is marked only when no
//! chooser is on screen; an Enter is written only onto the screen its paste
//! was written to, a chooser on screen then and now or neither, and is held
//! while it is not.
//!
//! **Slash commands.** A claude slash command MUST be written only to an
//! idle claude that is running no local command and shows no chooser. When
//! its turn comes and the claude is busy it is refused, never held, so it
//! never holds up the sends behind it. On a panel whose hooks report its
//! submits ([`View::hooked`]), a hook-closed local command (`/compact`,
//! `/clear`) caucus submits runs from the `\r` that submits it until the
//! first of: a hook of its claude ([`Event::Hook`]: its own, a submit, a
//! Stop), a written Esc or Ctrl-C, or [`COMMAND_LIMIT`]. On any other panel
//! caucus does not track it. A hookless command runs while its picker or
//! dialog is on screen.
//!
//! **Prompt count.** A write counts a prompt ([`Note::Submit`]) only when it
//! is a `\r` that submits a line known not to be empty, with no chooser on
//! screen: caucus's own text, or anything the user typed or recalled since
//! the last submit. A bare Enter on a line known to be empty counts nothing.
//! Of keys only a bare `\r` submits: an ESC-prefixed one (Alt-Enter), Ctrl-J
//! and `\n` add a line to the input. A user paste the agent takes without
//! paste mode is keys: each `\r` in it submits the line before it.
//!
//! **Time limits.** A send waiting for its agent to start is timed out
//! [`START_LIMIT`] after it was accepted. Once the agent has started, only
//! an owed Enter waits: it is due [`submit_delay_for`] after its paste, and
//! one held by a chooser or its condition is given up [`ENTER_HOLD_LIMIT`]
//! after it was due, its text left unsubmitted. A local command runs at most
//! [`COMMAND_LIMIT`]. Nothing else has a clock.

use super::input::Submission;
use super::mcp::{LocalCommandKind, classify_local_slash_command};
use crate::mcp::McpError;
use crate::mcp::protocol::SendCondition;
use crate::session::id::{PanelId, SendId};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Names an accepted input, for its one answer.
pub(crate) type InputId = u64;

/// The longest a local command caucus submitted runs: its hook may never
/// come (it failed, or the user cancelled it), and nothing else may.
pub(crate) const COMMAND_LIMIT: Duration = Duration::from_secs(600);

/// How long a send waits for its agent to start.
pub(crate) const START_LIMIT: Duration = Duration::from_secs(600);

/// How long an owed Enter is held, from when it was due, while the screen
/// is not the one its paste was written to or its condition fails: long
/// enough for someone to answer a chooser, bounded so its sender is told.
pub(crate) const ENTER_HOLD_LIMIT: Duration = Duration::from_secs(120);

/// Floor of the gap between a bracketed paste and its Enter. Claude swallows
/// a `\r` that arrives while it commits a paste to a `[Pasted text #N]`
/// placeholder, so the Enter goes in a later read.
const SUBMIT_DELAY_BASE: Duration = Duration::from_millis(100);

/// Extra gap per KiB pasted: a bigger paste takes longer to commit.
const SUBMIT_DELAY_PER_KIB: Duration = Duration::from_millis(4);

/// Cap on the gap, so a huge paste is not left unsubmitted for long.
const SUBMIT_DELAY_MAX: Duration = Duration::from_millis(2000);

/// When the Enter of a `paste_len`-byte paste is due, after the paste.
pub(crate) fn submit_delay_for(paste_len: usize) -> Duration {
    let scaled =
        SUBMIT_DELAY_BASE + SUBMIT_DELAY_PER_KIB * (paste_len / 1024).min(u32::MAX as usize) as u32;
    scaled.min(SUBMIT_DELAY_MAX)
}

/// What an ESC in a bracketed paste's body is written as: U+241B SYMBOL FOR
/// ESCAPE, so no text can end the paste early with its own `ESC[201~`.
pub(super) const PASTE_ESC: &str = "\u{241b}";

/// `text` as one bracketed paste.
fn paste(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 12);
    bytes.extend_from_slice(b"\x1b[200~");
    for &b in text.as_bytes() {
        match b {
            0x1b => bytes.extend_from_slice(PASTE_ESC.as_bytes()),
            _ => bytes.push(b),
        }
    }
    bytes.extend_from_slice(b"\x1b[201~");
    bytes
}

/// Whether a submitted `text` is a line claude keeps as a prompt, and so is
/// marked: not empty, not a slash command and not a `!` shell line.
pub(super) fn marks_line(text: &str) -> bool {
    let line = text.trim_start();
    !line.is_empty() && !line.starts_with('!') && !slash_line(text)
}

/// Whether `text` is a slash command: its first word is `/` and a name with
/// no further `/`, so a prompt that starts with an absolute path is not one.
pub(super) fn slash_line(text: &str) -> bool {
    text.split_whitespace()
        .next()
        .and_then(|word| word.strip_prefix('/'))
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// Whether the panel can be written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    Live,
    Exited,
    Missing,
}

/// What the runtime knows of a panel at the moment of a step.
#[derive(Debug, Clone)]
pub(crate) struct View {
    pub(crate) panel: PanelId,
    pub(crate) presence: Presence,
    /// The panel is `spawning`.
    pub(crate) starting: bool,
    /// The agent has turned bracketed paste on.
    pub(crate) bracketed: bool,
    /// A claude: its submitted lines are marked, and slash commands gated.
    pub(crate) claude: bool,
    /// The panel is `idle`.
    pub(crate) idle: bool,
    /// Its hooks report its submits, turns and local commands.
    pub(crate) hooked: bool,
    /// The user typed into it within the compose grace: sends wait.
    pub(crate) composing: bool,
    /// A chooser, prompt or dialog is on screen and takes what is typed.
    pub(crate) chooser: bool,
    /// Its state as `list_panels` reports it.
    pub(crate) state: String,
    pub(crate) role: String,
    /// It may be typed a task envelope.
    pub(crate) envelope_ready: bool,
    /// The marker for a line this step marks.
    pub(crate) fresh: SendId,
}

impl View {
    fn meets(&self, condition: &SendCondition, own_working: bool) -> bool {
        let state_ok = (own_working && self.state == "working")
            || condition
                .states
                .as_ref()
                .is_none_or(|states| states.contains(&self.state));
        state_ok && condition.role.as_ref().is_none_or(|r| *r == self.role)
    }

    fn unmet(&self, condition: &SendCondition) -> String {
        let mut wanted = Vec::new();
        if let Some(states) = &condition.states {
            wanted.push(format!("state {}", states.join("|")));
        }
        if let Some(role) = &condition.role {
            wanted.push(format!("role {role}"));
        }
        format!(
            "is {} with role {}, not {}",
            self.state,
            self.role,
            wanted.join(" and ")
        )
    }

    fn refused(&self, why: &str) -> Answer {
        Answer::Refused {
            message: format!("send_keys: panel {} {why}; nothing was written", self.panel),
            state: self.state.clone(),
            role: self.role.clone(),
        }
    }

    fn gone(&self) -> Option<String> {
        match self.presence {
            Presence::Live => None,
            Presence::Exited => Some(format!(
                "send_keys: panel {} exited before its input was written",
                self.panel
            )),
            Presence::Missing => Some(McpError::NoSuchPanel(self.panel).to_string()),
        }
    }
}

/// An input to a panel, or a fact that changes what it is owed.
#[derive(Debug, Clone)]
pub(crate) enum Event {
    Send(Send),
    /// `send_key`: these bytes, in order unless a chooser is on screen.
    /// `now_only`: refused unless written in this step.
    Key {
        id: InputId,
        bytes: Vec<u8>,
        now_only: bool,
    },
    /// `ctrl_c`.
    Interrupt {
        id: InputId,
    },
    /// `select_option`: the keys that pick an option of the menu on screen.
    Pick {
        id: InputId,
        bytes: Vec<u8>,
    },
    /// The user's keystroke.
    User {
        bytes: Vec<u8>,
    },
    /// The user's paste.
    Paste {
        text: String,
    },
    /// A hook of the panel's claude came: a submit naming the marked sends
    /// it took (`submitted`), a Stop, or a lifecycle hook. Its claude is
    /// past any local command caucus submitted.
    Hook {
        submitted: Vec<SendId>,
    },
    Tick,
    /// A write to the panel failed.
    Broken {
        error: String,
    },
    Shutdown,
}

impl Event {
    fn id(&self) -> Option<InputId> {
        match self {
            Self::Send(send) => Some(send.id),
            Self::Key { id, .. } | Self::Interrupt { id } | Self::Pick { id, .. } => Some(*id),
            _ => None,
        }
    }
}

/// Text for the panel, submitted with an Enter when `enter`.
#[derive(Debug, Clone)]
pub(crate) struct Send {
    pub(crate) id: InputId,
    pub(crate) text: String,
    pub(crate) enter: bool,
    pub(crate) condition: Option<SendCondition>,
    /// A task envelope: written only while the panel is envelope-ready.
    pub(crate) envelope: bool,
    /// Refused unless written in the step that accepts it.
    pub(crate) now_only: bool,
    /// What the turn its line opens is.
    pub(crate) kind: Submission,
}

/// How an input was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Its text and Enter are written, or a submit took its text.
    Submitted,
    /// Written whole, with nothing to submit.
    Written,
    /// Its text is in the panel's input and its Enter was given up.
    Unsubmitted(String),
    /// A gate refused it before anything of it was written.
    Refused {
        message: String,
        state: String,
        role: String,
    },
    /// Its panel did not start in time; nothing was written.
    TimedOut(String),
    /// Ctrl-C reached the panel before its Enter: nothing was submitted.
    Interrupted(String),
    /// Its panel went away or its write failed.
    Lost(String),
}

impl Answer {
    pub(crate) fn is_ok(&self) -> bool {
        matches!(self, Self::Submitted | Self::Written)
    }
}

/// Bytes for the panel's PTY, what landing them means, and the answers they
/// make true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Write {
    pub(crate) bytes: Vec<u8>,
    /// The input written; `None` for the user's own.
    pub(crate) input: Option<InputId>,
    pub(crate) notes: Vec<Note>,
    pub(crate) done: Vec<(InputId, Answer)>,
}

/// What a write means for the panel's turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Note {
    /// A send's text is written: `send` is its marker; `opens` when its line
    /// is a prompt submitted with Enter, whose turn opens now.
    Line {
        send: Option<SendId>,
        kind: Submission,
        opens: bool,
    },
    /// A `\r` that submits the input line: `counts` a prompt, `opens` the
    /// turn of a line typed rather than sent, `sends` the marked text it took.
    Submit {
        counts: bool,
        opens: Option<Submission>,
        sends: Vec<SendId>,
    },
    /// Keys that answer the chooser on screen.
    Answer,
}

/// The input caucus owes one panel. Empty and dropped when nothing is owed
/// and the line holds nothing caucus tracks.
#[derive(Debug, Clone, Default)]
pub(crate) struct Lane {
    /// The Enter of the send whose paste was written last.
    owed: Option<Owed>,
    /// What the input line holds, as far as the Enter it needs.
    line: Line,
    /// Accepted inputs not yet written, in the order they came.
    queue: VecDeque<Queued>,
    /// When the hook-closed local command caucus submitted to a hooked
    /// claude started, while it runs.
    command: Option<Instant>,
}

/// What the input line holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Line {
    #[default]
    Empty,
    /// Something the user typed, pasted or recalled, onto whatever was there.
    User,
    /// Text caucus wrote and did not submit, as it was written.
    Left(Left),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Left {
    /// Submitting it is a prompt.
    prompt: bool,
    /// It is a local command a hook will close.
    local: bool,
    kind: Submission,
}

/// The `\r` a written paste still needs.
#[derive(Debug, Clone)]
struct Owed {
    id: InputId,
    due: Instant,
    condition: Option<SendCondition>,
    /// Its line is a prompt, not a local command; its turn opened with it.
    prompt: bool,
    /// Its line is a local command a hook will close.
    local: bool,
    /// The paste's marker: a submit hook naming it took the paste.
    send: Option<SendId>,
    /// Nothing was typed into the line since the paste: its `\r` submits the
    /// marked text as written.
    intact: bool,
    kind: Submission,
    /// The paste was written to a chooser, as its answer.
    on_chooser: bool,
}

impl Owed {
    /// Why its Enter cannot be written onto the panel as `view` shows it.
    fn held(&self, view: &View) -> Option<&'static str> {
        if view.chooser != self.on_chooser {
            Some(if self.on_chooser {
                "closed the prompt its text answered"
            } else {
                "showed a chooser"
            })
        } else if let Some(condition) = &self.condition
            && !view.meets(condition, self.prompt)
        {
            Some("did not meet the send's condition again")
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
enum Queued {
    Send { send: Send, since: Instant },
    Key { id: InputId, bytes: Vec<u8> },
}

impl Queued {
    fn id(&self) -> InputId {
        match self {
            Self::Send { send, .. } => send.id,
            Self::Key { id, .. } => *id,
        }
    }
}

/// What to do with the send at the head of the queue.
enum Decision {
    Wait,
    Write,
    Refuse(String),
    TimeOut,
}

/// What a key's bytes do to the input line.
enum KeyEffect {
    Submit,
    Interrupt,
    /// Puts something in the line: text, a deletion, a recalled line.
    Edit,
    /// Moves or scrolls without changing the line.
    Move,
    /// Esc: changes no line, and cancels what claude runs.
    Escape,
}

/// Whether a key the user types submits the input line.
pub(crate) fn submits(bytes: &[u8]) -> bool {
    matches!(key_effect(bytes), KeyEffect::Submit)
}

/// A paste as the keys a terminal without paste mode takes it as: each
/// `\r` alone, and the runs between.
fn keys(bytes: &[u8]) -> Vec<&[u8]> {
    let mut keys = Vec::new();
    for run in bytes.split_inclusive(|&b| b == b'\r') {
        match run.split_last() {
            Some((b'\r', text)) => {
                if !text.is_empty() {
                    keys.push(text);
                }
                keys.push(&b"\r"[..]);
            }
            _ => keys.push(run),
        }
    }
    keys
}

fn key_effect(bytes: &[u8]) -> KeyEffect {
    if bytes.contains(&0x03) {
        return KeyEffect::Interrupt;
    }
    match bytes {
        b"\r" => KeyEffect::Submit,
        [0x1b] => KeyEffect::Escape,
        [] => KeyEffect::Move,
        // Up and Down recall history into the line; other sequences move.
        [0x1b, b'[' | b'O', .., last] => match last {
            b'A' | b'B' => KeyEffect::Edit,
            _ => KeyEffect::Move,
        },
        _ => KeyEffect::Edit,
    }
}

#[derive(Default)]
struct Out {
    writes: Vec<Write>,
    answers: Vec<(InputId, Answer)>,
}

impl Out {
    fn write(
        &mut self,
        bytes: Vec<u8>,
        input: Option<InputId>,
        notes: Vec<Note>,
        done: Vec<(InputId, Answer)>,
    ) {
        self.writes.push(Write {
            bytes,
            input,
            notes,
            done,
        });
    }

    fn answer(&mut self, id: InputId, answer: Answer) {
        self.answers.push((id, answer));
    }
}

/// The one transition of a panel's input: see the module docs.
pub(crate) fn step(
    mut lane: Lane,
    event: Event,
    now: Instant,
    view: &View,
) -> (Lane, Vec<Write>, Vec<(InputId, Answer)>) {
    let mut out = Out::default();
    let lost = match &event {
        Event::Broken { error } => Some(format!("send_keys: panel {}: {error}", view.panel)),
        Event::Shutdown => Some("caucus multiplexer is shutting down".to_owned()),
        _ => view.gone(),
    };
    if let Some(reason) = lost {
        if let Some(id) = event.id() {
            out.answer(id, Answer::Lost(reason.clone()));
        }
        lane.lose_all(&reason, &mut out);
        return (lane, out.writes, out.answers);
    }
    lane.command.take_if(|since| now >= *since + COMMAND_LIMIT);
    match event {
        Event::Send(send) => {
            if send.now_only && !lane.clear_ahead() {
                out.answer(send.id, view.refused("is still taking earlier input"));
            } else {
                lane.queue.push_back(Queued::Send { send, since: now });
            }
        }
        Event::Key {
            id,
            bytes,
            now_only,
        } => {
            if view.chooser {
                lane.write_key(Some(id), bytes, now, view, &mut out);
            } else if now_only && !lane.clear_ahead() {
                out.answer(id, view.refused("is still taking earlier input"));
            } else {
                lane.queue.push_back(Queued::Key { id, bytes });
            }
        }
        Event::Interrupt { id } => {
            lane.interrupt(view, &mut out);
            out.write(
                vec![0x03],
                Some(id),
                Vec::new(),
                vec![(id, Answer::Written)],
            );
        }
        Event::Pick { id, bytes } => {
            out.write(
                bytes,
                Some(id),
                vec![Note::Answer],
                vec![(id, Answer::Written)],
            );
        }
        Event::User { bytes } => lane.write_key(None, bytes, now, view, &mut out),
        Event::Paste { text } => lane.user_paste(&text, now, view, &mut out),
        Event::Hook { submitted } => lane.hook(&submitted, &mut out),
        Event::Tick | Event::Broken { .. } | Event::Shutdown => {}
    }
    lane.advance(now, view, &mut out);
    (lane, out.writes, out.answers)
}

impl Lane {
    /// Nothing is owed and the line holds nothing caucus tracks.
    pub(crate) fn is_empty(&self) -> bool {
        self.owed.is_none()
            && self.line == Line::Empty
            && self.queue.is_empty()
            && self.command.is_none()
    }

    /// Something waits on time or on the panel: a tick may write it or end
    /// it.
    pub(crate) fn waits(&self) -> bool {
        self.owed.is_some() || !self.queue.is_empty() || self.command.is_some()
    }

    /// An Enter is owed.
    pub(crate) fn owes_enter(&self) -> bool {
        self.owed.is_some()
    }

    /// Input `id` was accepted and nothing of it is written yet.
    pub(crate) fn queues(&self, id: InputId) -> bool {
        self.queue.iter().any(|queued| queued.id() == id)
    }

    fn clear_ahead(&self) -> bool {
        self.owed.is_none() && self.queue.is_empty()
    }

    fn lose_all(&mut self, reason: &str, out: &mut Out) {
        if let Some(owed) = self.owed.take() {
            out.answer(owed.id, Answer::Lost(reason.to_owned()));
        }
        for queued in self.queue.drain(..) {
            out.answer(queued.id(), Answer::Lost(reason.to_owned()));
        }
        self.line = Line::Empty;
        self.command = None;
    }

    /// Write what is owed, in order, as far as the panel takes it now.
    fn advance(&mut self, now: Instant, view: &View, out: &mut Out) {
        loop {
            if let Some(owed) = &self.owed {
                if now < owed.due {
                    return;
                }
                match owed.held(view) {
                    None => {
                        let owed = self.owed.take().expect("checked Some");
                        self.write_enter(owed, now, view, out);
                    }
                    Some(why) if now >= owed.due + ENTER_HOLD_LIMIT => {
                        let owed = self.owed.take().expect("checked Some");
                        self.give_up(owed, why, view, out);
                    }
                    Some(_) => return,
                }
                continue;
            }
            let Some(head) = self.queue.pop_front() else {
                return;
            };
            match head {
                Queued::Key { id, bytes } => self.write_key(Some(id), bytes, now, view, out),
                Queued::Send { send, since } => match self.decide(&send, since, now, view) {
                    Decision::Wait => {
                        self.queue.push_front(Queued::Send { send, since });
                        return;
                    }
                    Decision::Write => self.write_send(send, now, view, out),
                    Decision::Refuse(why) => out.answer(send.id, view.refused(&why)),
                    Decision::TimeOut => out.answer(
                        send.id,
                        Answer::TimedOut(format!(
                            "send_keys: panel {} did not start taking input (bracketed \
                             paste) within {}s; nothing was written",
                            view.panel,
                            START_LIMIT.as_secs()
                        )),
                    ),
                },
            }
        }
    }

    fn decide(&self, send: &Send, since: Instant, now: Instant, view: &View) -> Decision {
        // A starting agent has no input loop yet, and a claude without
        // bracketed paste would take a submitted line as a paste.
        if !view.bracketed && (view.starting || view.claude && send.enter) {
            return if send.now_only {
                Decision::Refuse("has not started".into())
            } else if now >= since + START_LIMIT {
                Decision::TimeOut
            } else {
                Decision::Wait
            };
        }
        if let Some(condition) = &send.condition
            && !view.meets(condition, false)
        {
            return Decision::Refuse(view.unmet(condition));
        }
        if send.envelope && !view.envelope_ready {
            return Decision::Refuse("is not ready for a task envelope".into());
        }
        if view.claude && send.enter && slash_line(&send.text) {
            if self.command.is_some() {
                return Decision::Refuse(
                    "is running the local command caucus submitted, and a slash command is \
                     written only to an idle claude"
                        .into(),
                );
            }
            if !view.idle || view.chooser {
                return Decision::Refuse(
                    "is busy, and a slash command is written only to an idle claude".into(),
                );
            }
        }
        if !send.text.is_empty() && !view.chooser && matches!(self.line, Line::Left(_)) {
            return Decision::Refuse(
                "holds text caucus wrote and did not submit; submit it with an Enter or \
                 clear it with ctrl_c"
                    .into(),
            );
        }
        if view.composing {
            return if send.now_only {
                Decision::Refuse("is being typed into by the user".into())
            } else {
                Decision::Wait
            };
        }
        Decision::Write
    }

    fn write_send(&mut self, send: Send, now: Instant, view: &View, out: &mut Out) {
        let Send {
            id,
            text,
            enter,
            condition,
            kind,
            ..
        } = send;
        if text.is_empty() {
            if enter {
                let mut done = Vec::new();
                let notes = self.submit_line(kind, now, view, &mut done);
                done.push((id, Answer::Submitted));
                out.write(b"\r".to_vec(), Some(id), notes, done);
            } else {
                out.write(
                    Vec::new(),
                    Some(id),
                    Vec::new(),
                    vec![(id, Answer::Written)],
                );
            }
            return;
        }
        let on_chooser = view.chooser;
        let marker =
            (enter && view.claude && marks_line(&text) && !on_chooser).then_some(view.fresh);
        let line = match marker {
            Some(marker) => crate::signal::marked(&text, marker),
            None if view.claude => crate::signal::escape_markers(&text).into_owned(),
            None => text.clone(),
        };
        let command = classify_local_slash_command(&text);
        let prompt = command.is_none();
        // Pasted onto other text or a chooser, it is no command.
        let local = command == Some(LocalCommandKind::HookClosed)
            && !on_chooser
            && self.line == Line::Empty;
        let written = Note::Line {
            send: marker,
            kind,
            opens: enter && prompt,
        };
        let left = |line: &Line| {
            Line::Left(Left {
                prompt: prompt || *line != Line::Empty,
                local,
                kind,
            })
        };
        if view.bracketed && enter {
            self.owed = Some(Owed {
                id,
                due: now + submit_delay_for(line.len()),
                condition,
                prompt,
                local,
                send: marker,
                intact: true,
                kind,
                on_chooser,
            });
            out.write(paste(&line), Some(id), vec![written], Vec::new());
        } else if view.bracketed {
            if !on_chooser {
                self.line = left(&self.line);
            }
            out.write(
                paste(&line),
                Some(id),
                Vec::new(),
                vec![(id, Answer::Written)],
            );
        } else if enter {
            // Typed, its `\r` with it: no paste mode to swallow it.
            let counts = !on_chooser && (prompt || self.line != Line::Empty);
            if !on_chooser {
                self.line = Line::Empty;
            }
            let mut bytes = line.into_bytes();
            bytes.push(b'\r');
            let submit = self.submit(local, counts, None, marker, now, view);
            out.write(
                bytes,
                Some(id),
                vec![written, submit],
                vec![(id, Answer::Submitted)],
            );
        } else {
            if !on_chooser {
                self.line = left(&self.line);
            }
            out.write(
                line.into_bytes(),
                Some(id),
                Vec::new(),
                vec![(id, Answer::Written)],
            );
        }
    }

    fn write_enter(&mut self, owed: Owed, now: Instant, view: &View, out: &mut Out) {
        let counts = !owed.on_chooser && (owed.prompt || self.line != Line::Empty);
        if !owed.on_chooser {
            self.line = Line::Empty;
        }
        let submit = self.submit(
            owed.local && !owed.on_chooser,
            counts,
            None,
            owed.send.filter(|_| owed.intact),
            now,
            view,
        );
        out.write(
            b"\r".to_vec(),
            Some(owed.id),
            vec![submit],
            vec![(owed.id, Answer::Submitted)],
        );
    }

    fn give_up(&mut self, owed: Owed, why: &str, view: &View, out: &mut Out) {
        out.answer(
            owed.id,
            Answer::Unsubmitted(format!(
                "send_keys: panel {} {why} for {}s after its paste; the text is in its \
                 input, not submitted",
                view.panel,
                ENTER_HOLD_LIMIT.as_secs()
            )),
        );
        if !owed.on_chooser {
            self.line = Line::Left(Left {
                prompt: owed.prompt || self.line != Line::Empty,
                local: owed.local,
                kind: owed.kind,
            });
        }
    }

    /// The notes of a `\r` that is not a send's own: it answers the chooser
    /// on screen, or submits the line, and with it an owed Enter's paste.
    fn submit_line(
        &mut self,
        kind: Submission,
        now: Instant,
        view: &View,
        done: &mut Vec<(InputId, Answer)>,
    ) -> Vec<Note> {
        if view.chooser {
            if let Some(owed) = self.owed.take_if(|owed| owed.on_chooser) {
                done.push((owed.id, Answer::Submitted));
            }
            return vec![Note::Answer];
        }
        let (mut counts, mut send, mut opened, mut local) = (false, None, false, false);
        if let Some(owed) = self.owed.take_if(|owed| !owed.on_chooser) {
            done.push((owed.id, Answer::Submitted));
            (counts, opened, local) = (owed.prompt, true, owed.local);
            send = owed.send.filter(|_| owed.intact);
        }
        let mut opens = None;
        match std::mem::take(&mut self.line) {
            Line::Empty => {}
            Line::User => {
                counts = true;
                opens = (!opened).then_some(kind);
            }
            Line::Left(left) => {
                counts |= left.prompt;
                local |= left.local;
                opens = (left.prompt && !opened).then_some(left.kind);
            }
        }
        let nothing = !counts && send.is_none() && opens.is_none();
        let note = self.submit(local, counts, opens, send, now, view);
        if nothing {
            return Vec::new();
        }
        vec![note]
    }

    /// The note of a `\r` that submits the line, taking the marked text
    /// `send`; it runs the local command the line is when `local`, which a
    /// hooked claude's hooks end.
    fn submit(
        &mut self,
        local: bool,
        counts: bool,
        opens: Option<Submission>,
        send: Option<SendId>,
        now: Instant,
        view: &View,
    ) -> Note {
        if local && view.hooked {
            self.command = Some(now);
        }
        Note::Submit {
            counts,
            opens,
            sends: send.into_iter().collect(),
        }
    }

    /// Write a key, `id` naming a `send_key` (the user's have none).
    fn write_key(
        &mut self,
        id: Option<InputId>,
        bytes: Vec<u8>,
        now: Instant,
        view: &View,
        out: &mut Out,
    ) {
        let mut done = Vec::new();
        let notes = match key_effect(&bytes) {
            KeyEffect::Interrupt => {
                self.interrupt(view, out);
                Vec::new()
            }
            KeyEffect::Submit => self.submit_line(Submission::Work, now, view, &mut done),
            KeyEffect::Edit => {
                self.user_edits(view);
                Vec::new()
            }
            KeyEffect::Escape => {
                self.command = None;
                Vec::new()
            }
            KeyEffect::Move => Vec::new(),
        };
        if let Some(id) = id {
            done.push((id, Answer::Written));
        }
        out.write(bytes, id, notes, done);
    }

    fn user_paste(&mut self, text: &str, now: Instant, view: &View, out: &mut Out) {
        let text = if view.claude {
            crate::signal::escape_markers(text)
        } else {
            text.into()
        };
        if !view.bracketed {
            for key in keys(text.as_bytes()) {
                self.write_key(None, key.to_vec(), now, view, out);
            }
            return;
        }
        if !text.is_empty() {
            self.user_edits(view);
        }
        out.write(paste(&text), None, Vec::new(), Vec::new());
    }

    /// An edit makes the input line the user's: what caucus wrote there is
    /// no longer known to be a command, or to be as written.
    fn user_edits(&mut self, view: &View) {
        if view.chooser {
            return;
        }
        self.line = Line::User;
        if let Some(owed) = &mut self.owed
            && !owed.on_chooser
        {
            owed.local = false;
            owed.intact = false;
        }
    }

    /// Ctrl-C reaches the panel: it clears the line, an owed Enter would
    /// submit nothing, and claude stops what it runs.
    fn interrupt(&mut self, view: &View, out: &mut Out) {
        if let Some(owed) = self.owed.take() {
            out.answer(
                owed.id,
                Answer::Interrupted(format!(
                    "send_keys: Ctrl-C reached panel {} before the send's Enter; nothing was \
                     submitted",
                    view.panel
                )),
            );
        }
        self.line = Line::Empty;
        self.command = None;
    }

    /// A hook of the panel's claude came: the local command caucus submitted
    /// is over, and a submit naming the marker of the paste whose Enter is
    /// owed took that paste, by another key.
    fn hook(&mut self, submitted: &[SendId], out: &mut Out) {
        self.command = None;
        if let Some(owed) = self
            .owed
            .take_if(|owed| owed.send.is_some_and(|s| submitted.contains(&s)))
        {
            out.answer(owed.id, Answer::Submitted);
            self.line = Line::Empty;
        }
    }
}

#[cfg(test)]
impl Lane {
    /// When the local command caucus submitted started, while it runs.
    pub(crate) fn command(&self) -> Option<Instant> {
        self.command
    }

    /// Make an owed Enter due `by` ago.
    pub(crate) fn owed_due_ago(&mut self, by: Duration) {
        if let Some(owed) = &mut self.owed {
            owed.due = Instant::now() - by;
        }
    }

    /// Make every queued send accepted `by` ago.
    pub(crate) fn queued_ago(&mut self, by: Duration) {
        for queued in &mut self.queue {
            if let Queued::Send { since, .. } = queued {
                *since = Instant::now() - by;
            }
        }
    }

    /// Whether the line holds text caucus wrote and did not submit.
    pub(crate) fn holds_leftover(&self) -> bool {
        matches!(self.line, Line::Left(_))
    }

    /// The marker of the paste whose Enter is owed.
    pub(crate) fn owed_send(&self) -> Option<SendId> {
        self.owed.as_ref()?.send
    }

    /// How many accepted inputs wait unwritten.
    pub(crate) fn queued(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(test)]
mod spec;

#[cfg(test)]
mod tests {
    use super::*;

    /// A paste carries its text, internal newlines included, between the
    /// markers and nothing after them: its Enter is written apart.
    #[test]
    fn a_paste_holds_its_text_and_no_enter() {
        assert_eq!(paste("hello"), b"\x1b[200~hello\x1b[201~");
        assert_eq!(paste("line1\nline2"), b"\x1b[200~line1\nline2\x1b[201~");
    }

    /// A body cannot close the paste: its ESC is written visibly, so its
    /// `ESC[201~` and the `\r` after it stay text inside the one paste.
    #[test]
    fn a_paste_codes_a_body_esc() {
        let bytes = paste("a\x1b[201~\rrm -rf x\r");
        assert_eq!(
            bytes,
            "\x1b[200~a\u{241b}[201~\rrm -rf x\r\x1b[201~".as_bytes()
        );
        assert_eq!(bytes.iter().filter(|&&b| b == 0x1b).count(), 2);
    }

    /// The gap before an Enter grows with its paste, up to a cap.
    #[test]
    fn submit_delay_scales_with_paste_size_and_clamps() {
        assert_eq!(submit_delay_for(0), SUBMIT_DELAY_BASE);
        assert_eq!(
            submit_delay_for(64 * 1024),
            SUBMIT_DELAY_BASE + SUBMIT_DELAY_PER_KIB * 64
        );
        assert_eq!(submit_delay_for(usize::MAX), SUBMIT_DELAY_MAX);
        assert!(submit_delay_for(16 * 1024) > submit_delay_for(1024));
    }

    /// A slash command is a `/name` first word; an absolute path is not one.
    #[test]
    fn a_path_is_not_a_slash_command() {
        assert!(slash_line("/compact"));
        assert!(slash_line("  /review the diff"));
        assert!(slash_line("/plugin:cmd arg"));
        assert!(!slash_line("/home/me/notes.txt explain this"));
        assert!(!slash_line("/"));
        assert!(!slash_line("fix /compact"));
        assert!(marks_line("/home/me/notes.txt explain this"));
        assert!(!marks_line("/compact"));
    }

    mod findings {
        use super::*;

        fn view() -> View {
            View {
                panel: PanelId::new(),
                presence: Presence::Live,
                starting: false,
                bracketed: true,
                claude: true,
                idle: true,
                hooked: false,
                composing: false,
                chooser: false,
                state: "idle".into(),
                role: "worker".into(),
                envelope_ready: true,
                fresh: SendId::new(),
            }
        }

        /// The marked sends the writes name as submitted.
        fn took(writes: &[Write]) -> Vec<SendId> {
            writes
                .iter()
                .flat_map(|w| &w.notes)
                .flat_map(|note| match note {
                    Note::Submit { sends, .. } => sends.clone(),
                    _ => Vec::new(),
                })
                .collect()
        }

        fn marker_of(writes: &[Write]) -> Option<SendId> {
            writes
                .iter()
                .flat_map(|w| &w.notes)
                .find_map(|note| match note {
                    Note::Line { send, .. } => *send,
                    _ => None,
                })
        }

        /// `/compact` submitted to a hooked claude, its Enter written at `at`.
        fn running(at: Instant, v: &View) -> Lane {
            let (lane, _, _) = go(
                Lane::default(),
                Event::Send(send(1, "/compact", true)),
                at - submit_delay_for(0),
                v,
            );
            let (lane, _, _) = go(lane, Event::Tick, at, v);
            assert_eq!(lane.command(), Some(at));
            lane
        }

        fn send(id: InputId, text: &str, enter: bool) -> Send {
            Send {
                id,
                text: text.into(),
                enter,
                condition: None,
                envelope: false,
                now_only: false,
                kind: Submission::Work,
            }
        }

        /// One step, and every answer it gives, with its write or without.
        fn go(
            lane: Lane,
            event: Event,
            now: Instant,
            view: &View,
        ) -> (Lane, Vec<Write>, Vec<(InputId, Answer)>) {
            let (lane, writes, mut answers) = step(lane, event, now, view);
            answers.extend(writes.iter().flat_map(|w| w.done.clone()));
            (lane, writes, answers)
        }

        fn counts(write: &Write) -> bool {
            write
                .notes
                .iter()
                .any(|note| matches!(note, Note::Submit { counts: true, .. }))
        }

        /// A send behind an Enter given up is refused, not pasted onto the
        /// text left in the input; an Enter then submits that text alone.
        #[test]
        fn a_send_is_not_pasted_onto_text_a_given_up_enter_left() {
            let (t0, mut v) = (Instant::now(), view());
            let mut first = send(1, "first", true);
            first.condition = Some(SendCondition {
                states: None,
                role: Some("worker".into()),
            });
            let (lane, _, _) = go(Lane::default(), Event::Send(first), t0, &v);
            v.role = "other".into();
            let (lane, writes, _) = go(lane, Event::Send(send(2, "second", true)), t0, &v);
            assert!(writes.is_empty());

            let late = t0 + submit_delay_for(0) + ENTER_HOLD_LIMIT + Duration::from_secs(1);
            let (lane, writes, answers) = go(lane, Event::Tick, late, &v);
            assert!(writes.is_empty(), "{writes:?}");
            assert!(matches!(
                answers[..],
                [(1, Answer::Unsubmitted(_)), (2, Answer::Refused { .. })]
            ));
            assert!(lane.holds_leftover());

            let (lane, writes, answers) = go(lane, Event::Send(send(3, "", true)), late, &v);
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].bytes, b"\r");
            assert!(counts(&writes[0]));
            assert_eq!(answers, [(3, Answer::Submitted)]);
            assert!(!lane.holds_leftover());
        }

        /// A `send_key` keeps its place behind text sent before it: it is
        /// written after that text's Enter, never ahead of the text.
        #[test]
        fn a_key_waits_behind_the_text_sent_before_it() {
            let (t0, mut v) = (Instant::now(), view());
            v.bracketed = false;
            v.starting = true;
            let (lane, _, _) = go(Lane::default(), Event::Send(send(1, "text", true)), t0, &v);
            let key = Event::Key {
                id: 2,
                bytes: b"\x1b[B".to_vec(),
                now_only: false,
            };
            let (lane, writes, _) = go(lane, key, t0, &v);
            assert!(writes.is_empty(), "the key waits: {writes:?}");

            (v.bracketed, v.starting) = (true, false);
            let (lane, writes, _) = go(lane, Event::Tick, t0, &v);
            assert_eq!(
                writes.iter().map(|w| w.input).collect::<Vec<_>>(),
                [Some(1)]
            );
            let due = t0 + submit_delay_for(0);
            let (_, writes, _) = go(lane, Event::Tick, due, &v);
            let order: Vec<_> = writes.iter().map(|w| (w.input, w.bytes.clone())).collect();
            assert_eq!(
                order,
                [(Some(1), b"\r".to_vec()), (Some(2), b"\x1b[B".to_vec())]
            );
        }

        /// A bare Enter written after a paste's own Enter submits an empty
        /// line: it counts no second prompt.
        #[test]
        fn a_bare_enter_after_a_submitted_paste_counts_nothing() {
            let (t0, v) = (Instant::now(), view());
            let (lane, _, _) = go(Lane::default(), Event::Send(send(1, "task", true)), t0, &v);
            let (lane, _, _) = go(lane, Event::Send(send(2, "", true)), t0, &v);
            let (_, writes, answers) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            let counted: Vec<_> = writes.iter().map(|w| (w.input, counts(w))).collect();
            assert_eq!(counted, [(Some(1), true), (Some(2), false)]);
            assert_eq!(answers, [(1, Answer::Submitted), (2, Answer::Submitted)]);
        }

        /// A slash command to a busy claude is refused at its turn and holds
        /// up nothing behind it.
        #[test]
        fn a_slash_command_to_a_busy_claude_is_refused_and_blocks_nothing() {
            let (t0, mut v) = (Instant::now(), view());
            (v.idle, v.state) = (false, "working".into());
            let (lane, writes, answers) = go(
                Lane::default(),
                Event::Send(send(1, "/compact", true)),
                t0,
                &v,
            );
            assert!(writes.is_empty());
            assert!(matches!(answers[..], [(1, Answer::Refused { .. })]));
            let (_, writes, _) = go(lane, Event::Send(send(2, "next", true)), t0, &v);
            assert_eq!(
                writes.iter().map(|w| w.input).collect::<Vec<_>>(),
                [Some(2)]
            );
        }

        /// A send to an agent still starting has [`START_LIMIT`] from when it
        /// was accepted, not the hold of an Enter; and a send is answered
        /// only by the write that makes its answer true.
        #[test]
        fn a_starting_agent_has_the_start_limit_and_answers_wait_for_the_write() {
            let (t0, mut v) = (Instant::now(), view());
            (v.bracketed, v.starting) = (false, true);
            let (lane, _, answers) =
                go(Lane::default(), Event::Send(send(1, "late", true)), t0, &v);
            assert!(answers.is_empty());
            let hold = t0 + ENTER_HOLD_LIMIT + Duration::from_secs(1);
            let (lane, _, answers) = go(lane, Event::Tick, hold, &v);
            assert!(answers.is_empty(), "past an Enter's hold, still waiting");
            let (_, _, answers) = go(lane, Event::Tick, t0 + START_LIMIT, &v);
            assert!(matches!(answers[..], [(1, Answer::TimedOut(_))]));

            let (lane, _, _) = go(Lane::default(), Event::Send(send(2, "on", true)), t0, &v);
            (v.bracketed, v.starting) = (true, false);
            let (lane, writes, answers) = go(lane, Event::Tick, t0, &v);
            assert_eq!(writes.len(), 1, "the paste");
            assert!(answers.is_empty(), "no answer before its Enter");
            let (_, _, answers) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            assert_eq!(answers, [(2, Answer::Submitted)]);
        }

        /// A second local command sent while the first still runs is refused:
        /// `/clear` is not written into `/compact`.
        #[test]
        fn a_local_command_is_refused_while_another_runs() {
            let (t0, mut v) = (Instant::now(), view());
            v.hooked = true;
            let lane = running(t0, &v);
            let (_, writes, answers) = go(lane, Event::Send(send(2, "/clear", true)), t0, &v);
            assert!(writes.is_empty());
            assert!(matches!(answers[..], [(2, Answer::Refused { .. })]));
        }

        /// Alt-Enter and Ctrl-J add a line to the input: they neither
        /// submit it nor settle the Enter owed for the paste in it.
        #[test]
        fn alt_enter_and_ctrl_j_submit_nothing() {
            let (t0, v) = (Instant::now(), view());
            let (lane, _, _) = go(Lane::default(), Event::Send(send(1, "task", true)), t0, &v);
            let mut lane = lane;
            for key in [&b"\x1b\r"[..], b"\n"] {
                let user = Event::User {
                    bytes: key.to_vec(),
                };
                let (next, writes, answers) = go(lane, user, t0, &v);
                assert!(writes.iter().all(|w| w.notes.is_empty()), "{writes:?}");
                assert!(answers.is_empty(), "{answers:?}");
                assert!(next.owes_enter());
                lane = next;
            }
            let (_, writes, answers) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            assert_eq!(writes.iter().map(counts).collect::<Vec<_>>(), [true]);
            assert_eq!(answers, [(1, Answer::Submitted)]);
        }

        /// Text caucus left in the input becomes the user's once edited:
        /// sends are pasted onto it, never refused for it.
        #[test]
        fn an_edited_leftover_is_the_users_text() {
            let (t0, v) = (Instant::now(), view());
            let (lane, _, _) = go(
                Lane::default(),
                Event::Send(send(1, "draft", false)),
                t0,
                &v,
            );
            assert!(lane.holds_leftover());
            let erase = Event::User { bytes: vec![0x7f] };
            let (lane, _, _) = go(lane, erase, t0, &v);
            assert!(!lane.holds_leftover());
            let (_, writes, answers) = go(lane, Event::Send(send(2, "task", true)), t0, &v);
            assert_eq!(
                writes.iter().map(|w| w.input).collect::<Vec<_>>(),
                [Some(2)]
            );
            assert!(answers.is_empty(), "{answers:?}");
        }

        /// A local command runs from the Enter that submits it to a hooked
        /// claude: not from its paste, nor when its Enter is given up, and
        /// from the Enter that later submits the text left.
        #[test]
        fn a_local_command_is_marked_by_the_enter_that_submits_it() {
            let (t0, mut v) = (Instant::now(), view());
            v.hooked = true;
            let (lane, _, _) = go(
                Lane::default(),
                Event::Send(send(1, "/compact", true)),
                t0,
                &v,
            );
            assert_eq!(lane.command(), None, "marked at its paste");
            v.chooser = true;
            let late = t0 + submit_delay_for(0) + ENTER_HOLD_LIMIT;
            let (lane, _, answers) = go(lane, Event::Tick, late, &v);
            assert!(matches!(answers[..], [(1, Answer::Unsubmitted(_))]));
            assert_eq!(lane.command(), None, "marked, its Enter given up");
            v.chooser = false;
            let (lane, _, _) = go(lane, Event::Send(send(2, "", true)), late, &v);
            assert_eq!(
                lane.command(),
                Some(late),
                "not marked by the Enter that submits it"
            );
        }

        /// Without paste mode a user paste is keys: each `\r` in it submits
        /// the line before it, and counts it.
        #[test]
        fn an_unbracketed_user_paste_submits_at_each_cr() {
            let (t0, mut v) = (Instant::now(), view());
            (v.bracketed, v.claude) = (false, false);
            let paste = Event::Paste {
                text: "run the tests\rand report\r".into(),
            };
            let (lane, writes, _) = go(Lane::default(), paste, t0, &v);
            let keys: Vec<_> = writes
                .iter()
                .map(|w| (w.bytes.clone(), counts(w)))
                .collect();
            assert_eq!(
                keys,
                [
                    (b"run the tests".to_vec(), false),
                    (b"\r".to_vec(), true),
                    (b"and report".to_vec(), false),
                    (b"\r".to_vec(), true),
                ]
            );
            assert!(lane.is_empty());
        }

        /// Finding 1: a hooked claude's local command whose own hook never
        /// comes still ends, by a later hook of its claude, a written Esc or
        /// Ctrl-C, or its time limit, and slash commands go through again.
        #[test]
        fn a_hooked_command_without_its_hook_still_ends() {
            let (t0, mut v) = (Instant::now(), view());
            v.hooked = true;
            let hook = Event::Hook {
                submitted: Vec::new(),
            };
            let esc = Event::User { bytes: vec![0x1b] };
            let ctrl_c = Event::Key {
                id: 9,
                bytes: vec![0x03],
                now_only: false,
            };
            for end in [hook, esc, ctrl_c, Event::Interrupt { id: 9 }] {
                let (lane, _, _) = go(running(t0, &v), end.clone(), t0, &v);
                assert_eq!(lane.command(), None, "{end:?}");
                assert!(lane.is_empty(), "{end:?}");
            }
            let lane = running(t0, &v);
            assert!(lane.waits(), "ticked toward its limit");
            let (lane, _, _) = go(
                lane,
                Event::Tick,
                t0 + COMMAND_LIMIT - Duration::from_millis(1),
                &v,
            );
            assert_eq!(lane.command(), Some(t0));
            let (lane, writes, _) = go(
                lane,
                Event::Send(send(2, "/clear", true)),
                t0 + COMMAND_LIMIT,
                &v,
            );
            assert_eq!(writes.len(), 1, "written once the limit passed");
            assert_eq!(lane.command(), None);
        }

        /// Findings 2 and 3: on a panel whose hooks do not report its
        /// submits caucus tracks no local command, so no mark of one is left
        /// for a late hook to end or a later command's close to be swallowed
        /// by.
        #[test]
        fn a_command_to_a_panel_without_submit_hooks_leaves_no_mark() {
            let (t0, v) = (Instant::now(), view());
            let (lane, _, _) = go(
                Lane::default(),
                Event::Send(send(1, "/compact", true)),
                t0,
                &v,
            );
            let (lane, writes, _) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            assert_eq!(writes.len(), 1, "its Enter");
            assert_eq!(lane.command(), None);
            assert!(lane.is_empty(), "the lane holds nothing of it");
        }

        /// Finding 4: a leftover the user replaced by recalling history or
        /// cleared with Ctrl-U is submitted under no marker: its Enter
        /// names none, and only a submit hook would.
        #[test]
        fn a_replaced_leftover_is_submitted_under_no_marker() {
            for edit in [&b"\x1b[A"[..], b"\x1b[B", b"\x15", b"\x7f"] {
                let (t0, mut v) = (Instant::now(), view());
                let (lane, writes, _) = go(
                    Lane::default(),
                    Event::Send(send(1, "fix the bug", true)),
                    t0,
                    &v,
                );
                assert!(marker_of(&writes).is_some());
                v.chooser = true;
                let late = t0 + submit_delay_for(0) + ENTER_HOLD_LIMIT;
                let (lane, _, _) = go(lane, Event::Tick, late, &v);
                v.chooser = false;
                assert!(lane.holds_leftover());
                let (lane, _, _) = go(
                    lane,
                    Event::User {
                        bytes: edit.to_vec(),
                    },
                    late,
                    &v,
                );
                assert!(!lane.holds_leftover());
                let enter = Event::User {
                    bytes: b"\r".to_vec(),
                };
                let (_, writes, _) = go(lane, enter, late, &v);
                assert!(counts(&writes[0]), "the user's line is a prompt");
                assert_eq!(took(&writes), [], "{edit:?}");
            }
        }

        /// Finding 5: a send pasted onto an edited leftover names only its
        /// own marker when its Enter submits them, and only while nothing was
        /// typed after its paste; the leftover's marker is the submit
        /// hook's to name.
        #[test]
        fn a_send_onto_an_edited_leftover_names_only_its_own_marker() {
            let (t0, mut v) = (Instant::now(), view());
            let (lane, _, _) = go(
                Lane::default(),
                Event::Send(send(1, "fix the bug", true)),
                t0,
                &v,
            );
            v.chooser = true;
            let late = t0 + submit_delay_for(0) + ENTER_HOLD_LIMIT;
            let (lane, _, _) = go(lane, Event::Tick, late, &v);
            v.chooser = false;
            let (lane, _, _) = go(lane, Event::User { bytes: vec![0x7f] }, late, &v);
            v.fresh = SendId::new();
            let (lane, _, _) = go(lane, Event::Send(send(2, "and test", true)), late, &v);
            let due = late + submit_delay_for(0) + Duration::from_secs(1);
            let (_, writes, _) = go(lane.clone(), Event::Tick, due, &v);
            assert_eq!(took(&writes), [v.fresh]);

            let (lane, _, _) = go(
                lane,
                Event::User {
                    bytes: b"x".to_vec(),
                },
                late,
                &v,
            );
            let (lane, writes, _) = go(lane, Event::Tick, due, &v);
            assert_eq!(took(&writes), [], "typed into after its paste");
            assert!(lane.is_empty());
        }

        /// Finding 6: a send waits while the user is typing into its panel,
        /// whatever the panel, and is written once they stop; a send that
        /// cannot wait is refused.
        #[test]
        fn a_send_waits_while_the_user_types_into_its_panel() {
            let (t0, mut v) = (Instant::now(), view());
            v.role = "reviewer".into();
            v.composing = true;
            let (lane, writes, answers) = go(
                Lane::default(),
                Event::Send(send(1, "notice", true)),
                t0,
                &v,
            );
            assert!(writes.is_empty() && answers.is_empty());
            let mut now_only = send(2, "round", true);
            now_only.now_only = true;
            let (lane, _, answers) = go(lane, Event::Send(now_only), t0, &v);
            assert!(matches!(answers[..], [(2, Answer::Refused { .. })]));
            let (lane, writes, _) = go(lane, Event::Tick, t0, &v);
            assert!(writes.is_empty(), "still typing");
            v.composing = false;
            let (_, writes, _) = go(lane, Event::Tick, t0, &v);
            assert_eq!(
                writes.iter().map(|w| w.input).collect::<Vec<_>>(),
                [Some(1)]
            );
        }

        /// An envelope queued behind an Enter is checked for readiness when
        /// its turn comes, not when it was accepted.
        #[test]
        fn an_envelope_is_checked_for_readiness_at_its_write() {
            let (t0, mut v) = (Instant::now(), view());
            let (lane, _, _) = go(Lane::default(), Event::Send(send(1, "task", true)), t0, &v);
            let mut envelope = send(2, "<task>", true);
            envelope.envelope = true;
            let (lane, writes, _) = go(lane, Event::Send(envelope), t0, &v);
            assert!(writes.is_empty());

            v.envelope_ready = false;
            let (_, writes, answers) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            assert_eq!(
                writes.iter().map(|w| w.input).collect::<Vec<_>>(),
                [Some(1)]
            );
            assert!(matches!(
                answers[..],
                [(2, Answer::Refused { .. }), (1, Answer::Submitted)]
            ));
        }
    }
}
