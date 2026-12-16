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
//! **Caucus never leaves its text in the input.** The input line is empty,
//! the user's, or holds the paste of the one send whose Enter is owed,
//! untouched since. Text of a send MUST NOT be written while that Enter is
//! owed, so no two sends share an Enter. A bare `\r` on the owed line is
//! that send's Enter, whoever presses it. Any other key or paste reaching
//! the line hands the whole line to the user: the send is answered
//! [`Answer::Unsubmitted`] and its marker dropped ([`Note::Dropped`]), so a
//! submit hook that names it later is the user's. Ctrl-C clears the line
//! and answers the send [`Answer::Interrupted`]. A send without Enter hands
//! its text to the user as written. While a chooser is on screen what
//! reaches the panel answers the chooser and leaves the line as it is. A
//! send waits while the user is typing into the panel ([`View::composing`])
//! and is then pasted onto the user's text, which its Enter submits with it.
//!
//! **Markers.** A `\r` names as submitted ([`Note::Submit`]) only a marker
//! the line holds as it was written: its own send's, or that of the paste
//! whose Enter it is.
//!
//! **One answer.** Every input with an id MUST be answered exactly once:
//! [`Answer::Submitted`], `Written`, `Unsubmitted`, `Refused`, `TimedOut`,
//! `Interrupted` or `Lost`. `Submitted` and `Written` are given only with the
//! write that makes them true, or when a submit hook names the send. The
//! user's keys and paste have no id and no one to answer.
//!
//! **Gates at the write.** Every gate is checked when the text it guards is
//! about to be written, never when the input is accepted: the agent has
//! started (bracketed paste is on, or for a non-claude without it, the panel
//! has left `spawning`), the send's [`SendCondition`], an envelope's
//! readiness, the slash-command rule, the user's typing, and the chooser. A
//! line is marked only when no chooser is on screen. An Enter is written
//! only onto the screen its paste was written to, a chooser on screen then
//! and now or neither, and is held while it is not.
//!
//! **Slash commands.** A slash command to a claude MUST be sent with its
//! Enter; one without is refused. It MUST be written only to an idle
//! claude that is running no local command and shows no chooser. When
//! its turn comes and the claude is busy it is refused, never held, so it
//! never holds up the sends behind it. On a claude, whose hooks report its
//! submits, turns and local commands for life, a hook-closed local command
//! (`/compact`, `/clear`) caucus submits runs from the `\r` that submits it
//! until the first of: a hook of its claude that fired after that `\r`
//! ([`Event::Hook`]: its own, a submit, a Stop), a written Esc or Ctrl-C, or
//! [`COMMAND_LIMIT`]. Whether a hook fired after that `\r` is told by the
//! machine the panel runs on, as an input offset; a hook it could not tell
//! of ends none. A hookless
//! command runs while its picker or dialog is on screen.
//!
//! **Submits.** A `\r` that submits a line the user typed or recalled opens
//! its turn ([`Note::Submit`]); one on a line known to be empty opens none.
//! Of keys only a bare `\r` submits: an ESC-prefixed one (Alt-Enter), Ctrl-J
//! and `\n` add a line to the input. A user paste the agent takes without
//! paste mode is keys: each `\r` in it submits the line before it.
//!
//! **Time limits.** A send waiting for its agent to start is timed out
//! [`START_LIMIT`] after it was accepted. Once the agent has started, only
//! an owed Enter waits: it is due [`submit_delay_for`] after its paste. One
//! held by a chooser that came over its line waits for the chooser to go,
//! however long; one whose paste answered a chooser that went is given up
//! [`ENTER_HOLD_LIMIT`] after it was due. A local command runs at most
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

/// How long the Enter of a paste that answered a chooser is held, from when
/// it was due, after that chooser went: its text went with the chooser, and
/// its sender is told.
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
    /// The input offset past the last byte written to the panel, counted
    /// from its spawn as the machine it runs on counts it.
    pub(crate) written: u64,
    pub(crate) presence: Presence,
    /// The panel is `spawning`.
    pub(crate) starting: bool,
    /// The agent has turned bracketed paste on.
    pub(crate) bracketed: bool,
    /// A claude, in Hook mode for life: its submitted lines are marked, its
    /// hooks report its submits, turns and local commands, and slash
    /// commands are gated.
    pub(crate) claude: bool,
    /// The panel is `idle`.
    pub(crate) idle: bool,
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
    fn meets(&self, condition: &SendCondition) -> bool {
        let state_ok = condition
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
    /// it took (`submitted`), a Stop, or a lifecycle hook. It fired once the
    /// input up to `entered` was written, or for the hook a local command
    /// ends with, began to be, as the machine the panel runs on told it
    /// ([`crate::signal::SignalEvent::enter_edge`]); its claude is past a
    /// local command whose `\r` that covers.
    Hook {
        submitted: Vec<SendId>,
        entered: Option<u64>,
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
    /// Its text was written and not submitted: the user took the line before
    /// its Enter, or the chooser it answered went.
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
    /// A `\r` that submits the input line: `opens` the turn of a line typed
    /// rather than sent, `sends` the marked text it took.
    Submit {
        opens: Option<Submission>,
        sends: Vec<SendId>,
    },
    /// The user took, or Ctrl-C cleared, the line holding the paste of a
    /// send whose Enter was owed, `send` its marker: nothing was submitted.
    Dropped { send: Option<SendId> },
    /// Keys that answer the chooser on screen, `opens` the turn they resume.
    Answer { opens: Submission },
    /// The Enter of a send of `kind` submitted a line no marker names it
    /// in, `end` the input offset past that Enter: its submit names no send.
    Unmarked { kind: Submission, end: u64 },
}

/// The input caucus owes one panel. Empty and dropped when nothing is owed
/// and the line holds nothing caucus tracks.
#[derive(Debug, Clone, Default)]
pub(crate) struct Lane {
    /// The Enter of the send whose paste was written last.
    owed: Option<Owed>,
    /// Whether the input line holds the user's text, under any owed paste.
    line: Line,
    /// Accepted inputs not yet written, in the order they came.
    queue: VecDeque<Queued>,
    /// The hook-closed local command caucus submitted to a claude, while it
    /// runs.
    command: Option<Command>,
}

/// A local command caucus submitted: when its `\r` was written, and the
/// input offset past it.
#[derive(Debug, Clone, Copy)]
struct Command {
    since: Instant,
    end: u64,
}

/// What the input line holds besides an owed paste.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Line {
    #[default]
    Empty,
    /// Something the user typed, pasted or recalled, or caucus handed over
    /// with a send without Enter.
    User,
}

/// The `\r` a written paste still needs. A paste to the input line is there
/// untouched while this is owed.
#[derive(Debug, Clone)]
struct Owed {
    id: InputId,
    kind: Submission,
    due: Instant,
    /// Its line is a local command a hook will close.
    local: bool,
    /// The paste's marker: a submit hook naming it took the paste.
    send: Option<SendId>,
    /// The paste was written to a chooser, as its answer.
    on_chooser: bool,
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
    /// Ctrl-C: clears the line and cancels what claude runs.
    Interrupt,
    /// Esc: cancels what claude runs, and reaches the line as any key.
    Escape,
    /// Any other key: the line is the user's.
    Other,
    /// No bytes: nothing reaches the panel.
    Nothing,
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
        [] => KeyEffect::Nothing,
        _ => KeyEffect::Other,
    }
}

#[derive(Default)]
struct Out {
    /// The input offset past the writes so far.
    end: u64,
    writes: Vec<Write>,
    answers: Vec<(InputId, Answer)>,
}

impl Out {
    /// The input offset past a write of `len` bytes made next.
    fn end_of(&self, len: usize) -> u64 {
        self.end + len as u64
    }

    fn write(
        &mut self,
        bytes: Vec<u8>,
        input: Option<InputId>,
        notes: Vec<Note>,
        done: Vec<(InputId, Answer)>,
    ) {
        self.end += bytes.len() as u64;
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
    let mut out = Out {
        end: view.written,
        ..Out::default()
    };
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
    lane.command.take_if(|c| now >= c.since + COMMAND_LIMIT);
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
            let mut done = Vec::new();
            let notes = lane.interrupt(view, &mut done);
            done.push((id, Answer::Written));
            out.write(vec![0x03], Some(id), notes, done);
        }
        Event::Pick { id, bytes } => {
            out.write(
                bytes,
                Some(id),
                vec![Note::Answer {
                    opens: Submission::Work,
                }],
                vec![(id, Answer::Written)],
            );
        }
        Event::User { bytes } => lane.write_key(None, bytes, now, view, &mut out),
        Event::Paste { text } => lane.user_paste(&text, now, view, &mut out),
        Event::Hook { submitted, entered } => lane.hook(&submitted, entered, &mut out),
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
                if view.chooser == owed.on_chooser {
                    let owed = self.owed.take().expect("checked Some");
                    self.write_enter(owed, now, view, out);
                } else if owed.on_chooser && now >= owed.due + ENTER_HOLD_LIMIT {
                    let owed = self.owed.take().expect("checked Some");
                    self.give_up(owed, view, out);
                } else {
                    return;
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
            && !view.meets(condition)
        {
            return Decision::Refuse(view.unmet(condition));
        }
        if send.envelope && !view.envelope_ready {
            return Decision::Refuse("is not ready for a task envelope".into());
        }
        if view.claude && !send.enter && slash_line(&send.text) {
            return Decision::Refuse(
                "was sent a slash command without its Enter, which is sent only with it".into(),
            );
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
            kind,
            ..
        } = send;
        if text.is_empty() {
            if enter {
                let mut done = Vec::new();
                let end = out.end_of(1);
                let notes = self.submit_line(Some(kind), now, end, view, &mut done);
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
        if view.bracketed && enter {
            self.owed = Some(Owed {
                id,
                kind,
                due: now + submit_delay_for(line.len()),
                local,
                send: marker,
                on_chooser,
            });
            out.write(paste(&line), Some(id), vec![written], Vec::new());
        } else if !enter {
            // Without its Enter the text is the user's to submit.
            if !on_chooser {
                self.line = Line::User;
            }
            let bytes = if view.bracketed {
                paste(&line)
            } else {
                line.into_bytes()
            };
            out.write(bytes, Some(id), Vec::new(), vec![(id, Answer::Written)]);
        } else {
            // Typed, its `\r` with it: no paste mode to swallow it.
            if !on_chooser {
                self.line = Line::Empty;
            }
            let mut bytes = line.into_bytes();
            bytes.push(b'\r');
            let end = out.end_of(bytes.len());
            let mut notes = vec![written, self.submit(local, None, marker, now, end, view)];
            if marker.is_none() && !on_chooser {
                notes.push(Note::Unmarked { kind, end });
            }
            out.write(bytes, Some(id), notes, vec![(id, Answer::Submitted)]);
        }
    }

    fn write_enter(&mut self, owed: Owed, now: Instant, view: &View, out: &mut Out) {
        if !owed.on_chooser {
            self.line = Line::Empty;
        }
        let end = out.end_of(1);
        let id = owed.id;
        let notes = self.submit_owed(owed, now, end, view);
        out.write(
            b"\r".to_vec(),
            Some(id),
            notes,
            vec![(id, Answer::Submitted)],
        );
    }

    /// The notes of the `\r` that submits `owed`'s paste, whoever wrote it.
    fn submit_owed(&mut self, owed: Owed, now: Instant, end: u64, view: &View) -> Vec<Note> {
        let mut notes = vec![self.submit(owed.local, None, owed.send, now, end, view)];
        if owed.send.is_none() && !owed.on_chooser {
            notes.push(Note::Unmarked {
                kind: owed.kind,
                end,
            });
        }
        notes
    }

    /// The chooser `owed`'s paste answered went with its text.
    fn give_up(&mut self, owed: Owed, view: &View, out: &mut Out) {
        out.answer(
            owed.id,
            Answer::Unsubmitted(format!(
                "send_keys: panel {} closed the prompt the send's text answered, and no \
                 prompt came back for {}s; nothing was submitted",
                view.panel,
                ENTER_HOLD_LIMIT.as_secs()
            )),
        );
    }

    /// The notes of a `\r` that is not a send's own: it answers the chooser
    /// on screen, or submits the line, and with it an owed Enter's paste.
    /// `by` is the kind of the empty send whose `\r` it is; `None` for a key.
    fn submit_line(
        &mut self,
        by: Option<Submission>,
        now: Instant,
        end: u64,
        view: &View,
        done: &mut Vec<(InputId, Answer)>,
    ) -> Vec<Note> {
        if view.chooser {
            let opens = match self.owed.take_if(|owed| owed.on_chooser) {
                Some(owed) => {
                    done.push((owed.id, Answer::Submitted));
                    owed.kind
                }
                None => by.unwrap_or(Submission::Work),
            };
            return vec![Note::Answer { opens }];
        }
        let line = std::mem::take(&mut self.line);
        if let Some(owed) = self.owed.take_if(|owed| !owed.on_chooser) {
            done.push((owed.id, Answer::Submitted));
            return self.submit_owed(owed, now, end, view);
        }
        match line {
            Line::Empty => Vec::new(),
            Line::User => {
                let opens = by.unwrap_or(Submission::Work);
                let mut notes = vec![self.submit(false, Some(opens), None, now, end, view)];
                if let Some(kind) = by {
                    notes.push(Note::Unmarked { kind, end });
                }
                notes
            }
        }
    }

    /// The note of a `\r` that submits the line, taking the marked text
    /// `send`, its write ending at input offset `end`; it runs the local
    /// command the line is when `local`, which a claude's hooks end.
    fn submit(
        &mut self,
        local: bool,
        opens: Option<Submission>,
        send: Option<SendId>,
        now: Instant,
        end: u64,
        view: &View,
    ) -> Note {
        if local && view.claude {
            self.command = Some(Command { since: now, end });
        }
        Note::Submit {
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
            KeyEffect::Interrupt => self.interrupt(view, &mut done),
            KeyEffect::Submit => {
                let end = out.end_of(bytes.len());
                self.submit_line(None, now, end, view, &mut done)
            }
            KeyEffect::Escape => {
                self.command = None;
                self.user_takes_line(view, &mut done)
            }
            KeyEffect::Other => self.user_takes_line(view, &mut done),
            KeyEffect::Nothing => Vec::new(),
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
        let mut done = Vec::new();
        let notes = if text.is_empty() {
            Vec::new()
        } else {
            self.user_takes_line(view, &mut done)
        };
        out.write(paste(&text), None, notes, done);
    }

    /// A key or paste of the user's reaches the input line: the line is
    /// theirs, and the send whose paste it held is not submitted. While a
    /// chooser is on screen it answers the chooser instead.
    fn user_takes_line(&mut self, view: &View, done: &mut Vec<(InputId, Answer)>) -> Vec<Note> {
        if view.chooser {
            return Vec::new();
        }
        self.line = Line::User;
        let Some(owed) = self.owed.take_if(|owed| !owed.on_chooser) else {
            return Vec::new();
        };
        done.push((
            owed.id,
            Answer::Unsubmitted(format!(
                "send_keys: the user typed into panel {} before the send's Enter; the line \
                 is theirs, not submitted",
                view.panel
            )),
        ));
        vec![Note::Dropped { send: owed.send }]
    }

    /// Ctrl-C reaches the panel: it clears the line, an owed Enter would
    /// submit nothing, and claude stops what it runs.
    fn interrupt(&mut self, view: &View, done: &mut Vec<(InputId, Answer)>) -> Vec<Note> {
        self.line = Line::Empty;
        self.command = None;
        let Some(owed) = self.owed.take() else {
            return Vec::new();
        };
        done.push((
            owed.id,
            Answer::Interrupted(format!(
                "send_keys: Ctrl-C reached panel {} before the send's Enter; nothing was \
                 submitted",
                view.panel
            )),
        ));
        vec![Note::Dropped { send: owed.send }]
    }

    /// A hook of the panel's claude came: the local command caucus submitted
    /// is over, and a submit naming the marker of the paste whose Enter is
    /// owed took that paste, by another key.
    fn hook(&mut self, submitted: &[SendId], entered: Option<u64>, out: &mut Out) {
        // A Stop of the turn before a command, late, fired before its `\r`.
        if self
            .command
            .is_some_and(|c| entered.is_some_and(|entered| entered >= c.end))
        {
            self.command = None;
        }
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
        self.command.map(|c| c.since)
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
                written: 0,
                presence: Presence::Live,
                starting: false,
                bracketed: true,
                claude: true,
                idle: true,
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

        /// `/compact` submitted to a claude, its Enter written at `at`.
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

        /// Whether the write submits a line that opens a turn or takes a send.
        fn opens_or_takes(write: &Write) -> bool {
            write
                .notes
                .iter()
                .any(|note| matches!(note, Note::Submit { .. }))
        }

        /// An owed Enter is held while a chooser covers its line, however
        /// long, and written once the chooser goes; the send behind it is
        /// then written, never refused for text left in the input. The
        /// send's condition was checked at its paste and is not again.
        #[test]
        fn an_enter_is_held_while_a_chooser_covers_its_line() {
            let (t0, mut v) = (Instant::now(), view());
            let mut first = send(1, "first", true);
            first.condition = Some(SendCondition {
                states: None,
                role: Some("worker".into()),
            });
            let (lane, writes, _) = go(Lane::default(), Event::Send(first), t0, &v);
            let marker = marker_of(&writes).unwrap();
            v.role = "other".into();
            let (lane, writes, _) = go(lane, Event::Send(send(2, "second", true)), t0, &v);
            assert!(writes.is_empty());

            v.chooser = true;
            let late = t0 + submit_delay_for(0) + ENTER_HOLD_LIMIT * 10;
            let (lane, writes, answers) = go(lane, Event::Tick, late, &v);
            assert!(writes.is_empty() && answers.is_empty(), "{answers:?}");
            assert!(lane.owes_enter());

            v.chooser = false;
            let (lane, writes, answers) = go(lane, Event::Tick, late, &v);
            assert_eq!(
                writes.iter().map(|w| w.input).collect::<Vec<_>>(),
                [Some(1), Some(2)]
            );
            assert_eq!(took(&writes[..1]), [marker]);
            assert_eq!(answers, [(1, Answer::Submitted)]);
            assert!(lane.owes_enter(), "the second send's Enter");
        }

        /// The Enter that submits a send whose text has no marker notes the
        /// send's kind and where it ends, whoever writes it; a marked send's
        /// does not, nor one answering a chooser, which no submit names.
        #[test]
        fn the_enter_of_an_unmarked_send_notes_its_kind() {
            let unmarked = |writes: &[Write]| -> Vec<Note> {
                writes
                    .iter()
                    .flat_map(|w| w.notes.clone())
                    .filter(|n| matches!(n, Note::Unmarked { .. }))
                    .collect()
            };
            let (t0, mut v) = (Instant::now(), view());
            let due = t0 + submit_delay_for(64);
            let enter = || Event::User {
                bytes: b"\r".to_vec(),
            };
            for (text, by_user, want) in [
                ("/clear", false, true),
                ("/clear", true, true),
                ("[gate] note", false, false),
            ] {
                let mut sent = send(1, text, true);
                sent.kind = Submission::Unwatched;
                let (lane, writes, _) = go(Lane::default(), Event::Send(sent), t0, &v);
                assert!(unmarked(&writes).is_empty(), "{text}: noted at its paste");
                let (_, writes, _) = if by_user {
                    go(lane, enter(), t0, &v)
                } else {
                    go(lane, Event::Tick, due, &v)
                };
                let want = want
                    .then_some(Note::Unmarked {
                        kind: Submission::Unwatched,
                        end: 1,
                    })
                    .into_iter()
                    .collect::<Vec<_>>();
                assert_eq!(unmarked(&writes), want, "{text}, by the user: {by_user}");
            }

            v.chooser = true;
            let mut answer = send(1, "2", true);
            answer.kind = Submission::Unwatched;
            let (lane, _, _) = go(Lane::default(), Event::Send(answer), t0, &v);
            let (_, writes, _) = go(lane, Event::Tick, due, &v);
            assert!(unmarked(&writes).is_empty(), "a chooser's answer was noted");
        }

        /// Keys that answer a chooser resume the turn as the send whose
        /// answer they submit, or whose own `\r` they are; a key of its own
        /// is work.
        #[test]
        fn a_chooser_answer_opens_as_the_send_it_submits() {
            let (t0, mut v) = (Instant::now(), view());
            v.chooser = true;
            let enter = Event::User {
                bytes: b"\r".to_vec(),
            };
            let answer_opens = |writes: &[Write]| {
                writes.iter().flat_map(|w| &w.notes).find_map(|n| match n {
                    Note::Answer { opens } => Some(*opens),
                    _ => None,
                })
            };
            let mut pasted = send(1, "2", true);
            pasted.kind = Submission::Unwatched;
            let (lane, _, _) = go(Lane::default(), Event::Send(pasted), t0, &v);
            let (_, writes, _) = go(lane, enter.clone(), t0, &v);
            assert_eq!(answer_opens(&writes), Some(Submission::Unwatched));

            let mut bare = send(2, "", true);
            bare.kind = Submission::Unwatched;
            let (_, writes, _) = go(Lane::default(), Event::Send(bare), t0, &v);
            assert_eq!(answer_opens(&writes), Some(Submission::Unwatched));

            let (_, writes, _) = go(Lane::default(), enter, t0, &v);
            assert_eq!(answer_opens(&writes), Some(Submission::Work));
        }

        /// A bare `\r` on the line holding an owed paste is that send's
        /// Enter, whoever presses it: it takes the paste's marker and
        /// answers the send. Onto a chooser that came over the line it is the
        /// chooser's answer, and the Enter stays owed.
        #[test]
        fn a_bare_enter_on_an_owed_line_is_that_sends_enter() {
            let (t0, mut v) = (Instant::now(), view());
            let (lane, writes, _) = go(
                Lane::default(),
                Event::Send(send(1, "fix it", true)),
                t0,
                &v,
            );
            let marker = marker_of(&writes).unwrap();
            let enter = Event::User {
                bytes: b"\r".to_vec(),
            };
            v.chooser = true;
            let (lane, writes, answers) = go(lane, enter.clone(), t0, &v);
            assert_eq!(
                writes[0].notes,
                [Note::Answer {
                    opens: Submission::Work
                }]
            );
            assert!(answers.is_empty() && lane.owes_enter());

            v.chooser = false;
            let (lane, writes, answers) = go(lane, enter, t0, &v);
            assert_eq!(took(&writes), [marker]);
            assert_eq!(
                writes[0].notes,
                [Note::Submit {
                    opens: None,
                    sends: vec![marker],
                }]
            );
            assert_eq!(answers, [(1, Answer::Submitted)]);
            assert!(lane.is_empty());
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
        /// line: it opens no second turn.
        #[test]
        fn a_bare_enter_after_a_submitted_paste_opens_nothing() {
            let (t0, v) = (Instant::now(), view());
            let (lane, _, _) = go(Lane::default(), Event::Send(send(1, "task", true)), t0, &v);
            let (lane, _, _) = go(lane, Event::Send(send(2, "", true)), t0, &v);
            let (_, writes, answers) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            let counted: Vec<_> = writes
                .iter()
                .map(|w| (w.input, opens_or_takes(w)))
                .collect();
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

        /// A slash command to a claude is sent with its Enter or not at all:
        /// without it, an Enter sent later would submit a command no one
        /// tracks. Any other agent takes it as text. A path is not a slash
        /// command and goes through.
        #[test]
        fn only_a_claude_refuses_a_slash_command_without_its_enter() {
            let (t0, v) = (Instant::now(), view());
            for v in [v.clone(), View { claude: false, ..v }] {
                let (_, writes, answers) = go(
                    Lane::default(),
                    Event::Send(send(1, "/compact", false)),
                    t0,
                    &v,
                );
                if v.claude {
                    assert!(writes.is_empty());
                    assert!(matches!(answers[..], [(1, Answer::Refused { .. })]));
                } else {
                    assert_eq!(writes.len(), 1);
                    assert_eq!(answers, [(1, Answer::Written)]);
                }
                let path = Event::Send(send(2, "/home/me/notes.txt", false));
                let (_, writes, answers) = go(Lane::default(), path, t0, &v);
                assert_eq!(writes.len(), 1);
                assert_eq!(answers, [(2, Answer::Written)]);
            }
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
            let (t0, v) = (Instant::now(), view());
            let lane = running(t0, &v);
            let (_, writes, answers) = go(lane, Event::Send(send(2, "/clear", true)), t0, &v);
            assert!(writes.is_empty());
            assert!(matches!(answers[..], [(2, Answer::Refused { .. })]));
        }

        /// A send without Enter hands its text to the user as written: a
        /// send after it is pasted onto it, never refused for it, and the
        /// Enter of that send names only its own marker.
        #[test]
        fn a_send_without_enter_hands_its_text_to_the_user() {
            let (t0, mut v) = (Instant::now(), view());
            let (lane, writes, answers) = go(
                Lane::default(),
                Event::Send(send(1, "draft", false)),
                t0,
                &v,
            );
            assert_eq!(marker_of(&writes), None);
            assert_eq!(answers, [(1, Answer::Written)]);
            v.fresh = SendId::new();
            let (lane, writes, answers) = go(lane, Event::Send(send(2, "task", true)), t0, &v);
            assert_eq!(
                writes.iter().map(|w| w.input).collect::<Vec<_>>(),
                [Some(2)]
            );
            assert!(answers.is_empty(), "{answers:?}");
            let (lane, writes, _) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            assert_eq!(took(&writes), [v.fresh]);
            assert!(lane.is_empty());
        }

        /// A local command runs from the Enter that submits it to a claude:
        /// not from its paste, nor while a chooser holds that Enter, but
        /// from the Enter written once the chooser goes.
        #[test]
        fn a_local_command_is_marked_by_the_enter_that_submits_it() {
            let (t0, mut v) = (Instant::now(), view());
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
            assert!(answers.is_empty(), "{answers:?}");
            assert_eq!(lane.command(), None, "marked while a chooser holds it");
            v.chooser = false;
            let (lane, _, answers) = go(lane, Event::Tick, late, &v);
            assert_eq!(answers, [(1, Answer::Submitted)]);
            assert_eq!(lane.command(), Some(late));
        }

        /// Without paste mode a user paste is keys: each `\r` in it submits
        /// the line before it, and opens its turn.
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
                .map(|w| (w.bytes.clone(), opens_or_takes(w)))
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

        /// A claude's local command whose own hook never comes still ends,
        /// by a later hook of its claude, a written Esc or Ctrl-C, or its
        /// time limit, and slash commands go through again.
        #[test]
        fn a_claudes_command_without_its_hook_still_ends() {
            let (t0, v) = (Instant::now(), view());
            let hook = Event::Hook {
                submitted: Vec::new(),
                entered: Some(1),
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
                assert!(!lane.waits(), "{end:?}");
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

        /// A hook ends a running command only if the machine the panel
        /// runs on had written the command's `\r` when it fired: one fired
        /// before it (a late Stop of the turn before) or at a point it could
        /// not tell leaves it running.
        #[test]
        fn a_hook_fired_before_a_commands_enter_leaves_it_running() {
            let t0 = Instant::now();
            let v = View {
                written: 100,
                ..view()
            };
            let hook = |entered| Event::Hook {
                submitted: Vec::new(),
                entered,
            };
            for entered in [Some(0), Some(100), None] {
                let (lane, _, _) = go(running(t0, &v), hook(entered), t0, &v);
                assert_eq!(lane.command(), Some(t0), "{entered:?}");
            }
            for entered in [Some(101), Some(150)] {
                let (lane, _, _) = go(running(t0, &v), hook(entered), t0, &v);
                assert_eq!(lane.command(), None, "{entered:?}");
            }
        }

        /// A claude's `/compact` runs from its own `\r`, before any hook of
        /// the claude came: a `/clear` sent meanwhile is refused, not written
        /// into the compaction. A Screen-mode panel's command leaves no mark.
        #[test]
        fn a_fresh_claudes_compact_runs_and_refuses_a_clear() {
            for claude in [true, false] {
                let (t0, mut v) = (Instant::now(), view());
                v.claude = claude;
                let (lane, _, _) = go(
                    Lane::default(),
                    Event::Send(send(1, "/compact", true)),
                    t0,
                    &v,
                );
                let due = t0 + submit_delay_for(0);
                let (lane, writes, _) = go(lane, Event::Tick, due, &v);
                assert_eq!(writes.len(), 1, "its Enter");
                assert_eq!(lane.command(), claude.then_some(due));
                let (_, writes, answers) = go(lane, Event::Send(send(2, "/clear", true)), due, &v);
                assert_eq!(writes.is_empty(), claude);
                let refused = matches!(answers[..], [(2, Answer::Refused { .. })]);
                assert_eq!(refused, claude, "{answers:?}");
            }
        }

        /// Every key but a bare `\r` that reaches an owed line hands it to
        /// the user: Forward Delete, arrows, history recall, Ctrl-U, Delete,
        /// text, Alt-Enter, Ctrl-J, Esc, Page Up, Tab, and a paste. The send
        /// is answered `Unsubmitted` with the write, its marker dropped, and
        /// the `\r` the user presses later is theirs: it opens their turn and
        /// names no marker. Ctrl-C clears the line instead.
        #[test]
        fn any_key_but_enter_hands_an_owed_line_to_the_user() {
            let keys: [&[u8]; 13] = [
                b"\x1b[3~", b"\x1b[D", b"\x1b[A", b"\x1b[B", b"\x15", b"\x7f", b"x", b"\x1b\r",
                b"\n", b"\x1b", b"\x1b[5~", b"\t", b"\x1bOD",
            ];
            let events = keys
                .iter()
                .map(|key| Event::User {
                    bytes: key.to_vec(),
                })
                .chain([Event::Paste {
                    text: "more".into(),
                }]);
            for event in events {
                let (t0, v) = (Instant::now(), view());
                let (lane, writes, _) = go(
                    Lane::default(),
                    Event::Send(send(1, "fix it", true)),
                    t0,
                    &v,
                );
                let marker = marker_of(&writes).unwrap();
                let (lane, writes, answers) = go(lane, event.clone(), t0, &v);
                assert_eq!(
                    writes[0].notes,
                    [Note::Dropped { send: Some(marker) }],
                    "{event:?}"
                );
                assert!(
                    matches!(answers[..], [(1, Answer::Unsubmitted(_))]),
                    "{event:?}: {answers:?}"
                );
                assert!(!lane.owes_enter(), "{event:?}");
                let enter = Event::User {
                    bytes: b"\r".to_vec(),
                };
                let (lane, writes, _) = go(lane, enter, t0 + submit_delay_for(0), &v);
                assert_eq!(
                    writes[0].notes,
                    [Note::Submit {
                        opens: Some(Submission::Work),
                        sends: Vec::new(),
                    }],
                    "{event:?}"
                );
                assert!(lane.is_empty(), "{event:?}");
            }

            let (t0, v) = (Instant::now(), view());
            let (lane, writes, _) = go(
                Lane::default(),
                Event::Send(send(1, "fix it", true)),
                t0,
                &v,
            );
            let marker = marker_of(&writes).unwrap();
            let ctrl_c = Event::User { bytes: vec![0x03] };
            let (lane, writes, answers) = go(lane, ctrl_c, t0, &v);
            assert_eq!(writes[0].notes, [Note::Dropped { send: Some(marker) }]);
            assert!(matches!(answers[..], [(1, Answer::Interrupted(_))]));
            assert!(lane.is_empty(), "the line is cleared");
        }

        /// While a chooser covers an owed line, the user's keys answer the
        /// chooser and leave the line to the send's Enter.
        #[test]
        fn keys_onto_a_chooser_leave_an_owed_line() {
            let (t0, mut v) = (Instant::now(), view());
            let (lane, writes, _) = go(
                Lane::default(),
                Event::Send(send(1, "fix it", true)),
                t0,
                &v,
            );
            let marker = marker_of(&writes).unwrap();
            v.chooser = true;
            let (lane, writes, answers) = go(
                lane,
                Event::User {
                    bytes: b"2".to_vec(),
                },
                t0,
                &v,
            );
            assert!(writes[0].notes.is_empty() && answers.is_empty());
            let (lane, _, answers) = go(lane, Event::Paste { text: "x".into() }, t0, &v);
            assert!(answers.is_empty() && lane.owes_enter());
            v.chooser = false;
            let (_, writes, answers) = go(lane, Event::Tick, t0 + submit_delay_for(0), &v);
            assert_eq!(took(&writes), [marker]);
            assert_eq!(answers, [(1, Answer::Submitted)]);
        }

        /// An envelope whose line the user takes is not delivered: it is
        /// answered `Unsubmitted`, its marker dropped, and the line the user
        /// submits is their own work, not the envelope.
        #[test]
        fn an_envelope_whose_line_the_user_takes_is_not_delivered() {
            let (t0, v) = (Instant::now(), view());
            let mut envelope = send(1, "[task 1 from main] do it", true);
            (envelope.envelope, envelope.kind) = (true, Submission::TaskEnvelope);
            let (lane, writes, _) = go(Lane::default(), Event::Send(envelope), t0, &v);
            let marker = marker_of(&writes).unwrap();
            let (lane, writes, answers) = go(
                lane,
                Event::User {
                    bytes: b"x".to_vec(),
                },
                t0,
                &v,
            );
            assert_eq!(writes[0].notes, [Note::Dropped { send: Some(marker) }]);
            assert!(matches!(answers[..], [(1, Answer::Unsubmitted(_))]));
            let enter = Event::User {
                bytes: b"\r".to_vec(),
            };
            let (_, writes, _) = go(lane, enter, t0, &v);
            assert_eq!(
                writes[0].notes,
                [Note::Submit {
                    opens: Some(Submission::Work),
                    sends: Vec::new(),
                }]
            );
        }

        /// A send waits while the user is typing into its panel, whatever the
        /// panel, and is written once they stop; a send that cannot wait is
        /// refused.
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
