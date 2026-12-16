use super::input::Submission;
use super::lane::{self, Answer, Event, InputId, Lane, Note, Presence, Send, View};
use super::rounds::PanelNotice;
use super::spawn_async::Site;
use super::*;
use crate::agent::derive_state::DerivedState;
use crate::config::hosts::LOCAL_HOST;
use crate::mcp::protocol::{
    BroadcastSend, ControlResponse, Placement, RoleAsk, SendCondition, SendStatus,
};
use crate::mcp::{HostSummary, McpError, McpToolSurface, PanelSummary, ReadPanelMode};
use crate::panel::lifecycle::PanelState;
use crate::role::spec::AgentCli;
use crate::session::id::PanelId;
use crate::session::id::SendId;
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;
use tokio::sync::oneshot;
use tracing::warn;

/// A panel's state as `list_panels` reports it: the manifest's derived state
/// with a live grid prompt overlaid, or the coarse panel state before the
/// panel has a manifest. `wait` holds on this same value, so it returns on
/// exactly the state `list_panels` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReportedState {
    Derived(DerivedState),
    Coarse(PanelState),
}

impl ReportedState {
    /// A live grid-detected prompt (selection menu or `[y/n]`) overlays the
    /// derived state: no Stop hook fires while one is open, so the
    /// signal-derived state alone would read `working`. A booting panel
    /// reads its coarse `spawning` ([`PanelState::manifest_reports_state`]).
    fn of(
        manifest: Option<&AgentManifest>,
        coarse: PanelState,
        blocked: Option<&rounds::BlockedPrompt>,
    ) -> Self {
        match manifest.filter(|_| coarse.manifest_reports_state()) {
            Some(m) => Self::Derived(Multiplexer::overlay_blocked_state(
                m.derived_state(),
                blocked,
            )),
            None => Self::Coarse(coarse),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Derived(state) => state.as_str(),
            Self::Coarse(state) => state.label(),
        }
    }

    /// Mid-turn: neither settled nor stopped on something that needs the
    /// main worker.
    pub(crate) fn is_busy(self) -> bool {
        matches!(
            self,
            Self::Derived(DerivedState::Working)
                | Self::Coarse(PanelState::Spawning | PanelState::Working)
        )
    }
}

impl Multiplexer {
    /// The [`ReportedState`] of `panel`, or `None` if it does not exist.
    pub(crate) fn reported_state(&mut self, panel: PanelId) -> Option<ReportedState> {
        let p = self.panels.iter().find(|p| p.id == panel)?;
        let (generation, coarse) = (p.grid().generation(), p.state());
        let blocked = self.panel_blocked_cached(panel, generation);
        Some(ReportedState::of(
            self.manifests.get(&panel),
            coarse,
            blocked.as_ref(),
        ))
    }
}

/// The main worker's MCP tool surface, backed by the live panel registry
/// (`docs/design.md` §0 #4). Every method runs on the multiplexer's own
/// thread — control jobs are executed by [`Multiplexer::drain_control`] inside
/// the event loop, never concurrently with `pump_all` (Invariant I-5).
impl McpToolSurface for Multiplexer {
    fn send_keys(&mut self, panel: PanelId, text: &str, enter: bool) -> Result<(), McpError> {
        if !self.panels.iter().any(|p| p.id == panel) {
            return Err(McpError::NoSuchPanel(panel));
        }
        let id = self.input_id();
        let answers = self.feed(
            panel,
            Event::Send(Send {
                id,
                text: text.to_owned(),
                enter,
                condition: None,
                envelope: false,
                now_only: true,
                kind: Submission::Work,
            }),
        );
        self.answer_now(id, answers, text)
    }

    fn send_key(&mut self, panel: PanelId, key: &str) -> Result<(), McpError> {
        let bytes = key_bytes(key).map_err(McpError::Tool)?;
        if !self.panels.iter().any(|p| p.id == panel) {
            return Err(McpError::NoSuchPanel(panel));
        }
        let id = self.input_id();
        let answers = self.feed(
            panel,
            Event::Key {
                id,
                bytes,
                now_only: true,
            },
        );
        self.answer_now(id, answers, key)
    }

    fn ctrl_c(&mut self, panel: PanelId) -> Result<(), McpError> {
        if !self.panels.iter().any(|p| p.id == panel) {
            return Err(McpError::NoSuchPanel(panel));
        }
        let id = self.input_id();
        let answers = self.feed(panel, Event::Interrupt { id });
        self.answer_now(id, answers, "Ctrl-C")
    }

    fn read_panel(&self, panel: PanelId, mode: ReadPanelMode) -> Result<String, McpError> {
        let p = self
            .panels
            .iter()
            .find(|p| p.id == panel)
            .ok_or(McpError::NoSuchPanel(panel))?;
        Ok(match mode {
            ReadPanelMode::Screen => Self::screen_text(p),
            ReadPanelMode::Scrollback => Self::scrollback_text(p),
            ReadPanelMode::SinceLastTurn => {
                // Whole-turn capture (`docs/design.md` §8.5), rendered to
                // readable text — the main worker never races the screen and
                // is never handed raw escape sequences.
                let (cols, _) = p.grid().size();
                // Memoized: a repeated read of the same turn skips the replay.
                p.capture()
                    .rendered_since_last_turn(cols, Self::rendered_capture_text)
            }
            ReadPanelMode::LastMessage => self
                .manifests
                .get(&panel)
                .and_then(|m| m.last_message().map(str::to_string))
                .unwrap_or_default(),
            // `turn` can fail (spilled / out of range), so it returns early
            // rather than yielding a `String` into this match.
            ReadPanelMode::Turn(index) => return Self::read_turn(p, index),
        })
    }

    fn spawn_role(&mut self, ask: &RoleAsk, placement: Placement) -> Result<PanelId, McpError> {
        // Worktree creation is the slow part (`git worktree add`). The real
        // socket path defers it off the event loop (see
        // [`Multiplexer::begin_spawn_role_worktree`] / `poll_pending_spawns`);
        // this synchronous trait method — kept for direct callers and tests —
        // creates it inline, then shares the same finish path.
        if placement.worktree {
            self.admit_worktree_spawn(ask, placement.host.as_deref())
                .map_err(|e| McpError::Tool(format!("spawn_role: {e:#}")))?;
        }
        let worktree = match (placement.worktree, &placement.host) {
            (false, _) => None,
            (true, None) => Some(self.create_role_worktree(&ask.role)?),
            (true, Some(host)) => {
                return Err(McpError::Tool(format!(
                    "spawn_role: a worktree on host {host} is made only on the control socket's deferred path"
                )));
            }
        };
        let site = Site {
            host: placement.host,
            worktree,
        };
        self.finish_spawn_role(ask, site)
    }

    fn kill_panel(&mut self, panel: PanelId) -> Result<(), McpError> {
        if !self.panels.iter().any(|p| p.id == panel) {
            return Err(McpError::NoSuchPanel(panel));
        }
        // Delegate to the inherent single-owner destruction path.
        Multiplexer::kill_panel(self, panel)
            .map_err(|e| McpError::Tool(format!("kill_panel: {e:#}")))
    }

    fn restart_panel(&mut self, panel: PanelId) -> Result<PanelId, McpError> {
        if !self.panels.iter().any(|p| p.id == panel) {
            return Err(McpError::NoSuchPanel(panel));
        }
        // Delegate to the inherent restart path; a refused restart (the main
        // panel) or a failed respawn surfaces as a tool error.
        Multiplexer::restart_panel(self, panel)
            .map_err(|e| McpError::Tool(format!("restart_panel: {e:#}")))
    }

    fn list_panels(&mut self) -> Vec<PanelSummary> {
        let generations: Vec<(PanelId, u64)> = self
            .panels
            .iter()
            .map(|p| (p.id, p.grid().generation()))
            .collect();
        let blocked: Vec<_> = generations
            .into_iter()
            .map(|(id, generation)| self.panel_blocked_cached(id, generation))
            .collect();
        self.panels
            .iter()
            .zip(blocked)
            .map(|(p, blocked)| {
                let manifest = self.manifests.get(&p.id);
                let state = ReportedState::of(manifest, p.state(), blocked.as_ref());
                PanelSummary {
                    panel_id: p.id,
                    role: p.role.clone(),
                    label: manifest.and_then(|m| m.label.clone()),
                    state: state.as_str().to_string(),
                    agent_cli: manifest.map_or(AgentCli::Claude, |m| m.agent_cli),
                    host: p.pty.host().unwrap_or(LOCAL_HOST).to_string(),
                    // The manifest holds the live worktree path and the model
                    // override; the branch lives in `worktree_branches` (it
                    // outlives the path, which is removed on shutdown).
                    worktree_path: manifest
                        .and_then(|m| m.worktree_path.as_ref())
                        .map(|path| path.display().to_string()),
                    branch: self.worktree_branches.get(&p.id).cloned(),
                    model: manifest.and_then(|m| m.model.clone()),
                    transcript_path: manifest
                        .and_then(|m| m.transcript_path())
                        .map(|path| path.display().to_string()),
                    last_note: manifest.and_then(|m| m.last_note()).map(str::to_string),
                    last_notification: manifest
                        .and_then(|m| m.last_notification())
                        .map(str::to_string),
                }
            })
            .collect()
    }

    fn list_hosts(&self) -> Vec<HostSummary> {
        self.host_summaries()
    }

    fn read_menu(&mut self, panel: PanelId) -> Result<String, McpError> {
        if !self.panels.iter().any(|p| p.id == panel) {
            return Err(McpError::NoSuchPanel(panel));
        }
        Ok(match self.panel_menu(panel) {
            Some(menu) => Self::render_menu(&menu),
            None => "(no selection menu visible on this panel)".to_string(),
        })
    }

    fn select_option(&mut self, panel: PanelId, index: usize) -> Result<(), McpError> {
        if !self.panels.iter().any(|p| p.id == panel) {
            return Err(McpError::NoSuchPanel(panel));
        }
        let menu = self
            .panel_menu(panel)
            .ok_or_else(|| McpError::Tool("no selection menu visible on this panel".into()))?;
        let target = menu
            .options
            .iter()
            .position(|o| o.number == index)
            .ok_or_else(|| {
                McpError::Tool(format!(
                    "no option {index} in the menu (options 1..={})",
                    menu.options.len()
                ))
            })?;
        let bytes = Self::menu_nav_bytes(menu.cursor, target);
        let id = self.input_id();
        let answers = self.feed(panel, Event::Pick { id, bytes });
        self.answer_now(id, answers, "select_option")
    }
}

/// The bytes a real press of the key named `key` sends.
fn key_bytes(key: &str) -> Result<Vec<u8>, String> {
    let event = crate::input::parse_key_name(key).map_err(|e| format!("send_key: {e}"))?;
    crate::input::encode_key(&event)
        .ok_or_else(|| format!("send_key: `{key}` has no terminal encoding"))
}

/// The message of an answer that is not ok.
fn response_message(answer: Answer) -> String {
    match response(answer) {
        ControlResponse::Error { message }
        | ControlResponse::Unsubmitted { message }
        | ControlResponse::Refused { message, .. } => message,
        other => format!("{other:?}"),
    }
}

/// What a control-socket caller is told of `answer`.
fn response(answer: Answer) -> ControlResponse {
    match answer {
        Answer::Submitted | Answer::Written => ControlResponse::Ok,
        Answer::Unsubmitted(message) => ControlResponse::Unsubmitted { message },
        Answer::Refused {
            message,
            state,
            role,
        } => ControlResponse::Refused {
            message,
            state,
            role,
        },
        Answer::TimedOut(message) | Answer::Interrupted(message) | Answer::Lost(message) => {
            ControlResponse::Error { message }
        }
    }
}

impl Multiplexer {
    /// `send_keys` from the control socket, `condition` its `if_state` /
    /// `if_role`, `kind` what the turns it opens are: `reply` is answered
    /// once the send is ([`lane::step`]).
    pub(super) fn begin_send_keys(
        &mut self,
        panel: PanelId,
        text: &str,
        enter: bool,
        condition: Option<SendCondition>,
        kind: Submission,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        let id = self.input_id();
        self.begin_send(
            Send {
                id,
                text: text.to_owned(),
                enter,
                condition,
                envelope: false,
                now_only: false,
                kind,
            },
            panel,
            reply,
        );
    }

    /// Accept `send` for `panel`, `reply` answered when it is.
    pub(super) fn begin_send(
        &mut self,
        send: Send,
        panel: PanelId,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        self.replies.insert(send.id, Reply::Caller(reply));
        self.feed(panel, Event::Send(send));
    }

    /// `send_key` from the control socket.
    pub(crate) fn begin_send_key(
        &mut self,
        panel: PanelId,
        key: &str,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        let bytes = match key_bytes(key) {
            Ok(bytes) => bytes,
            Err(e) => {
                let _ = reply.send(ControlResponse::error(e));
                return;
            }
        };
        let id = self.input_id();
        self.replies.insert(id, Reply::Caller(reply));
        self.feed(
            panel,
            Event::Key {
                id,
                bytes,
                now_only: false,
            },
        );
    }

    /// `broadcast`: the same `text` sent to each of `panels` — a round's
    /// fan-out (`docs/design.md` §4) — as `send_keys` would send it. A send
    /// that fails does not stop the others. `reply` is answered at once, in
    /// the caller's order, with where each send stood: an answer is never
    /// waited for, and a send not yet written is reported queued, never
    /// delivered. One that fails later is told to `caller`, the panel that
    /// made the broadcast, as a notice ([`PanelNotice::Undelivered`]); with no
    /// caller it is logged.
    pub(crate) fn begin_broadcast(
        &mut self,
        panels: &[PanelId],
        text: &str,
        enter: bool,
        caller: Option<PanelId>,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        let mut sends = Vec::with_capacity(panels.len());
        for &panel in panels {
            let id = self.input_id();
            let send = Send {
                id,
                text: text.to_owned(),
                enter,
                condition: None,
                envelope: false,
                now_only: false,
                kind: Submission::Work,
            };
            let answers = self.feed(panel, Event::Send(send));
            let (status, reason) = match answers.into_iter().find(|(answered, _)| *answered == id) {
                Some((_, answer)) if answer.is_ok() => (SendStatus::Written, None),
                Some((_, Answer::Refused { message, .. })) => (SendStatus::Refused, Some(message)),
                Some((_, answer)) => (SendStatus::Failed, Some(response_message(answer))),
                None => {
                    let role = self
                        .panels
                        .iter()
                        .find(|p| p.id == panel)
                        .map_or_else(String::new, |p| p.role.clone());
                    self.replies.insert(
                        id,
                        Reply::Notice {
                            panel,
                            role,
                            caller,
                        },
                    );
                    let queued = self.lanes.get(&panel).is_some_and(|lane| lane.queues(id));
                    let status = if queued {
                        SendStatus::Queued
                    } else {
                        SendStatus::Written
                    };
                    (status, None)
                }
            };
            sends.push(BroadcastSend {
                panel,
                status,
                reason,
            });
        }
        let _ = reply.send(ControlResponse::Broadcast { sends });
    }

    /// The answer `answers` give `id`, for a caller that cannot wait. An
    /// input still owed its Enter is answered later: into
    /// `dropped-rounds.log`, `text` with it, unless it is submitted.
    fn answer_now(
        &mut self,
        id: InputId,
        answers: Vec<(InputId, Answer)>,
        text: &str,
    ) -> Result<(), McpError> {
        match answers.into_iter().find(|(answered, _)| *answered == id) {
            Some((_, answer)) if answer.is_ok() => Ok(()),
            Some((_, answer)) => match response(answer) {
                ControlResponse::Error { message }
                | ControlResponse::Unsubmitted { message }
                | ControlResponse::Refused { message, .. } => Err(McpError::Tool(message)),
                other => Err(McpError::Tool(format!("{other:?}"))),
            },
            None => {
                self.replies.insert(id, Reply::Spill(text.to_owned()));
                Ok(())
            }
        }
    }

    /// Answer every input still owed: caucus is shutting down.
    pub(crate) fn abort_pending_sends(&mut self) {
        let panels: Vec<PanelId> = self.lanes.keys().copied().collect();
        for panel in panels {
            self.feed(panel, Event::Shutdown);
        }
    }
}

/// Local slash commands that run no agent turn but *do* announce their
/// completion through a lifecycle hook caucus installs (`PostCompact` /
/// `SessionStart` — `docs/design.md` §7.9).
const HOOK_CLOSED_LOCAL_COMMANDS: &[&str] = &["/compact", "/clear"];

/// Local slash commands that run no agent turn and fire **no hook at all** —
/// pure client-side UI inside the agent CLI.
///
/// Deliberately conservative, because the two failure directions are not
/// symmetric:
///  * **Omitting** a genuinely-local command degrades gracefully — the panel
///    wedges `Working` until [`Multiplexer::poll_lost_turns`] reconciles it
///    (§7.9 layer 3). Late, but correct.
///  * **Wrongly listing** a command that really does run an agent turn is much
///    worse — caucus would open no turn and arm no watch for real work, so the
///    worker's result would never reach main at all.
///
/// So this lists only commands that are unambiguously client-local UI. Anything
/// that can run a turn (`/init`, `/review`, `/security-review`, `/pr-comments`,
/// and every user-defined command) is deliberately absent. When unsure, leave
/// it out and let reconciliation handle it.
const HOOKLESS_LOCAL_COMMANDS: &[&str] = &[
    "/model",
    "/status",
    "/cost",
    "/help",
    "/config",
    "/agents",
    "/mcp",
    "/memory",
    "/permissions",
    "/hooks",
    "/doctor",
    "/vim",
    "/terminal-setup",
    "/login",
    "/logout",
    "/resume",
    "/release-notes",
    "/upgrade",
    "/privacy-settings",
    "/exit",
    "/quit",
];

/// How a submitted line classifies as a local slash command — the distinction
/// is what, if anything, will later close it. See [`McpToolSurface::send_keys`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalCommandKind {
    /// A lifecycle hook (`PostCompact` / `SessionStart`) will report completion.
    HookClosed,
    /// Nothing will ever report completion; the command is pure client UI.
    Hookless,
}

/// Classify a submitted line as a *local* Claude Code slash command — a client
/// builtin that runs no agent turn and fires no Stop hook — or `None` for an
/// ordinary prompt.
///
/// First-token match on a word boundary: `/compact focus on X` is still
/// `/compact` (it takes instructions), while `/compactify` is an ordinary
/// prompt.
pub(crate) fn classify_local_slash_command(text: &str) -> Option<LocalCommandKind> {
    let first = text.split_whitespace().next()?;
    if HOOK_CLOSED_LOCAL_COMMANDS.contains(&first) {
        Some(LocalCommandKind::HookClosed)
    } else if HOOKLESS_LOCAL_COMMANDS.contains(&first) {
        Some(LocalCommandKind::Hookless)
    } else {
        None
    }
}

/// Where an input's answer goes.
pub(crate) enum Reply {
    /// A control-socket caller or the outbox, waiting on the channel.
    Caller(oneshot::Sender<ControlResponse>),
    /// A `broadcast` send its caller was told is written or queued: an
    /// answer that is not ok goes to `caller` as a notice, or to the log when
    /// the user made the broadcast.
    Notice {
        panel: PanelId,
        role: String,
        caller: Option<PanelId>,
    },
    /// A caucus delivery whose caller went on when its text was written:
    /// its text goes to `dropped-rounds.log` if it is not submitted.
    Spill(String),
}

impl Multiplexer {
    pub(super) fn input_id(&mut self) -> InputId {
        self.next_input += 1;
        self.next_input
    }

    /// Run `event` through `panel`'s lane ([`lane::step`]): make its writes
    /// in order, deliver its answers, and return them. The only path by which
    /// caucus writes to a panel's PTY.
    pub(super) fn feed(&mut self, panel: PanelId, event: Event) -> Vec<(InputId, Answer)> {
        let view = self.lane_view(panel);
        let lane = self.lanes.remove(&panel).unwrap_or_default();
        let (lane, writes, mut answers) = lane::step(lane, event, Instant::now(), &view);
        if !lane.is_empty() {
            self.lanes.insert(panel, lane);
        }
        let mut broken: Option<String> = None;
        for write in writes {
            if broken.is_none()
                && let Err(error) = self.apply_write(panel, &write)
            {
                warn!(panel = %panel, error = %error, "panel write failed");
                broken = Some(error);
            }
            match &broken {
                None => answers.extend(write.done),
                Some(error) => answers.extend(write.done.into_iter().map(|(id, _)| {
                    (
                        id,
                        Answer::Lost(format!("send_keys: panel {panel}: {error}")),
                    )
                })),
            }
        }
        for (id, answer) in &answers {
            self.route(*id, answer);
        }
        if let Some(error) = broken {
            answers.extend(self.feed(panel, Event::Broken { error }));
        }
        answers
    }

    /// The panel as [`lane::step`] sees it now.
    fn lane_view(&mut self, panel: PanelId) -> View {
        let found = self.panels.iter().find(|p| p.id == panel).map(|p| {
            (
                p.state(),
                p.grid().bracketed_paste(),
                p.grid().generation(),
                p.role.clone(),
                p.pty.input_end(),
            )
        });
        let Some((state, bracketed, generation, role, written)) = found else {
            return View {
                panel,
                written: 0,
                presence: Presence::Missing,
                starting: false,
                bracketed: false,
                claude: false,
                idle: false,
                composing: false,
                chooser: false,
                state: String::new(),
                role: String::new(),
                envelope_ready: false,
                fresh: SendId::new(),
            };
        };
        let chooser = self
            .panel_screen_cached(panel, generation)
            .is_some_and(|scan| scan.blocked.is_some() || scan.dialog);
        let reported = self
            .reported_state(panel)
            .map_or_else(String::new, |s| s.as_str().to_owned());
        View {
            panel,
            written,
            presence: if state == PanelState::Exited {
                Presence::Exited
            } else {
                Presence::Live
            },
            starting: state == PanelState::Spawning,
            bracketed,
            claude: self.hook_mode(panel),
            idle: state == PanelState::Idle,
            composing: !self.compose_quiet(panel),
            chooser,
            state: reported,
            role,
            envelope_ready: self.envelope_ready(panel),
            fresh: SendId::new(),
        }
    }

    /// Write `write` to `panel`'s PTY and keep its turns by its notes.
    fn apply_write(&mut self, panel: PanelId, write: &lane::Write) -> Result<(), String> {
        let p = self
            .panels
            .iter_mut()
            .find(|p| p.id == panel)
            .ok_or_else(|| McpError::NoSuchPanel(panel).to_string())?;
        if !write.bytes.is_empty() {
            p.write_input(&write.bytes).map_err(|e| e.to_string())?;
        }
        let turns = p.capture().total_turns();
        let hooked = self.hook_mode(panel);
        for note in &write.notes {
            match *note {
                Note::Line { send, kind, opens } => {
                    if let Some(id) = send {
                        self.sends.paste(panel, id, kind, turns);
                    }
                    self.pasted_turn.remove(&panel);
                    if opens {
                        let opened = self.open_turn(panel, kind);
                        let turn = opened.working.then(|| {
                            let p = self.panels.iter().find(|p| p.id == panel);
                            p.map_or(0, |p| p.capture().total_turns())
                        });
                        if turn.is_some() || opened.watch.is_some() {
                            let (watch, mark) = (opened.watch, opened.mark);
                            let pasted = super::input::PastedTurn { turn, watch, mark };
                            self.pasted_turn.insert(panel, pasted);
                        }
                    }
                }
                // A Hook-mode panel's hooks say what a `\r` submitted.
                Note::Submit { opens, ref sends } => {
                    self.pasted_turn.remove(&panel);
                    if !sends.is_empty() {
                        self.sends.enter(panel, sends);
                    }
                    if !hooked && let Some(kind) = opens {
                        self.open_turn(panel, kind);
                    }
                }
                Note::Answer { opens } => {
                    self.pasted_turn.remove(&panel);
                    if !hooked {
                        self.open_turn(panel, opens);
                    }
                }
                Note::Unmarked { kind, end } => {
                    if hooked {
                        self.sends.unmarked(panel, kind, end);
                    }
                }
                // A submit hook that names it later finds no record: the
                // line it took is the user's.
                Note::Dropped { send } => {
                    if let Some(send) = send {
                        self.sends.dropped(panel, send);
                    }
                    self.withdraw_pasted_turn(panel);
                }
            }
        }
        Ok(())
    }

    /// Deliver `answer` to whoever waits for input `id`.
    fn route(&mut self, id: InputId, answer: &Answer) {
        match self.replies.remove(&id) {
            Some(Reply::Caller(reply)) => {
                // A closed channel: the caller hung up; nothing to tell.
                let _ = reply.send(response(answer.clone()));
            }
            Some(Reply::Notice {
                panel,
                role,
                caller,
            }) if !answer.is_ok() => {
                let reason = response_message(answer.clone());
                match caller {
                    Some(to) => self.enqueue_notice(PanelNotice::Undelivered {
                        to,
                        panel,
                        role,
                        reason,
                    }),
                    None => warn!(
                        %panel,
                        %role,
                        %reason,
                        "a broadcast send the user made did not go through"
                    ),
                }
            }
            Some(Reply::Spill(text)) if !answer.is_ok() => {
                warn!(
                    ?answer,
                    "caucus delivery not submitted; spilling to dropped-rounds.log"
                );
                self.append_dropped_round(
                    "----- caucus delivery written but not submitted -----",
                    &text,
                );
            }
            Some(Reply::Notice { .. } | Reply::Spill(_)) | None => {}
        }
    }

    /// Tick every lane with something waiting, so what is due is written
    /// and what waited too long is answered; drop the lanes of panels gone.
    /// Called once per event-loop tick, after `pump_all` has parsed this
    /// tick's output.
    pub(crate) fn poll_pending_submits(&mut self) {
        let lanes: Vec<(PanelId, bool)> = self
            .lanes
            .iter()
            .map(|(&panel, lane)| (panel, lane.waits()))
            .collect();
        for (panel, waits) in lanes {
            if waits {
                self.feed(panel, Event::Tick);
            } else if !self.panels.iter().any(|p| p.id == panel) {
                self.lanes.remove(&panel);
            }
        }
    }

    /// Whether `panel` owes the submitting `\r` of a paste already written.
    pub(crate) fn submit_pending(&self, panel: PanelId) -> bool {
        self.lanes.get(&panel).is_some_and(Lane::owes_enter)
    }

    /// The input offset past the last Enter this machine wrote to `panel`
    /// whose `edge` came before a hook of its fired at `fired_ns`, on this
    /// machine's clock ([`crate::signal::SignalEvent::enter_edge`]).
    pub(super) fn entered_here(
        &self,
        panel: PanelId,
        fired_ns: Option<u64>,
        edge: crate::pty::EnterEdge,
    ) -> Option<u64> {
        let p = self.panels.iter().find(|p| p.id == panel)?;
        p.pty.entered_before(fired_ns?, edge)
    }

    /// A hook of `panel`'s claude came, a submit naming the marked sends
    /// `submitted`, fired once the panel's input up to `entered` was written
    /// ([`crate::signal::TurnSignal::entered`]): its lane learns whether the
    /// claude is past a local command caucus submitted before the hook
    /// fired, and which owed paste another key submitted ([`Event::Hook`]).
    /// By the same rule it settles the unmarked sends entered before it
    /// fired, and returns the kind of the one entered last, whose line a
    /// submit naming no send submitted ([`sends::SendBook::hook`](super::sends::SendBook::hook)).
    /// Only a Hook-mode panel's hooks reach it.
    pub(super) fn hook_came(
        &mut self,
        panel: PanelId,
        submitted: &[SendId],
        entered: Option<u64>,
    ) -> Option<Submission> {
        if !self.hook_mode(panel) {
            return None;
        }
        let unmarked = self.sends.hook(panel, entered);
        if self.lanes.contains_key(&panel) {
            self.feed(
                panel,
                Event::Hook {
                    submitted: submitted.to_vec(),
                    entered,
                },
            );
        }
        unmarked
    }
}

#[cfg(test)]
impl Multiplexer {
    /// Mark a panel as having received a prompt: open a capture turn and
    /// flip it to `Working` (`docs/design.md` §4), as a `\r` that submits a
    /// typed line does on a Screen-mode panel.
    pub(crate) fn note_prompt_delivered(&mut self, panel_id: PanelId) {
        self.open_turn(panel_id, Submission::Work);
    }

    /// The compose hold on the main panel.
    pub(crate) fn main_compose(&self) -> Option<Instant> {
        let main = self.main_panel_id?;
        self.compose_since.get(&main).copied()
    }

    /// Set or clear the compose hold on the main panel.
    pub(crate) fn set_main_compose(&mut self, at: Option<Instant>) {
        let main = self.main_panel_id.expect("a main panel");
        match at {
            Some(at) => self.compose_since.insert(main, at),
            None => self.compose_since.remove(&main),
        };
    }

    /// Pump until `done` holds, or a deadline far beyond any healthy wait
    /// passes: whether it came to hold.
    pub(super) fn pump_until(&mut self, mut done: impl FnMut(&mut Self) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.pump_all();
            if done(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Type a mark of its own into `panel` and pump until its echo shows: a
    /// tty echoes in order, so all written to it before has echoed. A screen
    /// asserted not to show something is read after this.
    pub(super) fn echo_sync(&mut self, panel: PanelId) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mark = format!("[sync {n}]");
        let p = self.panels.iter_mut().find(|p| p.id == panel).unwrap();
        p.write_input(mark.as_bytes()).unwrap();
        let rows = |mux: &Self| {
            let grid = mux.panels.iter().find(|p| p.id == panel).unwrap().grid();
            (0..grid.size().1)
                .map(|row| grid.row_text(row))
                .collect::<String>()
        };
        let echoed = self.pump_until(|mux| rows(mux).contains(&mark));
        assert!(echoed, "{mark} never echoed: {}", rows(self));
    }

    /// Make every owed Enter due now, as if its hold had passed.
    pub(super) fn enters_due(&mut self) {
        for lane in self.lanes.values_mut() {
            lane.owed_due_ago(Duration::from_millis(1));
        }
    }

    /// Put every queued send past [`lane::START_LIMIT`].
    pub(super) fn held_input_overdue(&mut self) {
        for lane in self.lanes.values_mut() {
            lane.queued_ago(lane::START_LIMIT + Duration::from_millis(1));
        }
    }

    /// Put every owed Enter past [`lane::ENTER_HOLD_LIMIT`].
    pub(super) fn held_enters_overdue(&mut self) {
        for lane in self.lanes.values_mut() {
            lane.owed_due_ago(lane::ENTER_HOLD_LIMIT + Duration::from_millis(1));
        }
    }

    /// Send `text`, submitted, as a send of `kind` on `condition`, `reply`
    /// answered when it is.
    pub(super) fn begin_send_if(
        &mut self,
        panel: PanelId,
        text: &str,
        condition: SendCondition,
        reply: oneshot::Sender<ControlResponse>,
        kind: Submission,
    ) {
        let id = self.input_id();
        let send = Send {
            id,
            text: text.to_owned(),
            enter: true,
            condition: Some(condition),
            envelope: false,
            now_only: false,
            kind,
        };
        self.begin_send(send, panel, reply);
    }
}

impl Multiplexer {
    /// Whether `panel` is in Hook mode, for life: it runs claude, which
    /// caucus started only once its hooks were installed
    /// ([`crate::hook::check_installed`]), so its hooks report its submits,
    /// turns and local commands, and caucus marks the texts it submits to
    /// it, which its submit hook and transcript give back. Every other panel is in Screen
    /// mode: its turns are its `\r`s' and its screen's, and no hook changes
    /// them or its commands.
    pub(super) fn hook_mode(&self, panel: PanelId) -> bool {
        self.manifests
            .get(&panel)
            .is_some_and(|m| m.agent_cli == AgentCli::Claude)
    }
    /// Render a panel's turn at absolute `index` for the `turn` read mode.
    ///
    /// An in-memory turn (closed or the open one) renders to readable text via
    /// the same grid replay `since_last_turn` uses. An `index` that is out of
    /// range, or has spilled to disk, is an error naming what is available: the
    /// spilled turns are concatenated in the panel log with no per-turn
    /// boundary, so they cannot be sliced back out by index (only the in-memory
    /// ring is individually addressable).
    fn read_turn(p: &Panel, index: usize) -> Result<String, McpError> {
        let cap = p.capture();
        if let Some(bytes) = cap.turn_bytes(index) {
            let (cols, _) = p.grid().size();
            return Ok(Self::rendered_capture_text(bytes, cols));
        }
        let total = cap.total_turns();
        if index >= total {
            return Err(McpError::Tool(format!(
                "no turn {index}: this panel has {total} turn(s) so far \
                 (valid indices 0..{total})"
            )));
        }
        let log = cap
            .log_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "(no panel log configured)".to_string());
        Err(McpError::Tool(format!(
            "turn {index} has scrolled out of memory: the {spilled} oldest turn(s) \
             are concatenated in the panel log {log} (no per-turn boundary), only \
             the most recent {in_mem} in-memory turn(s) are individually readable",
            spilled = cap.spilled_turns(),
            in_mem = cap.turns().len(),
        )))
    }

    /// Render a detected [`crate::term::Menu`] as readable text for the main
    /// worker: the question, the numbered options (the highlighted one marked),
    /// and how to answer.
    pub(crate) fn render_menu(menu: &crate::term::Menu) -> String {
        let mut out = String::from("selection menu:\n");
        if !menu.question.is_empty() {
            out.push_str(&format!("question: {}\n", menu.question));
        }
        for (i, opt) in menu.options.iter().enumerate() {
            let marker = if i == menu.cursor { "❯ " } else { "  " };
            out.push_str(&format!("{marker}{}. {}\n", opt.number, opt.label));
        }
        out.push_str("(answer with select_option(panel, <number>))");
        out
    }

    /// Bytes that move a chooser's cursor from `cursor` to `target` and submit:
    /// `|target-cursor|` arrow keys (down when target is lower, up otherwise)
    /// then Enter. Reuses [`crate::input::encode_key`] so the xterm sequences
    /// match what a real keyboard would send.
    fn menu_nav_bytes(cursor: usize, target: usize) -> Vec<u8> {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (code, count) = if target >= cursor {
            (KeyCode::Down, target - cursor)
        } else {
            (KeyCode::Up, cursor - target)
        };
        let arrow =
            crate::input::encode_key(&KeyEvent::new(code, KeyModifiers::NONE)).unwrap_or_default();
        let mut bytes = Vec::new();
        for _ in 0..count {
            bytes.extend_from_slice(&arrow);
        }
        bytes.extend_from_slice(
            &crate::input::encode_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap_or_default(),
        );
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::session::runtime::test_support::*;
    use tempfile::TempDir;

    /// End to end on a real terminal: the agent reads one paste, whatever
    /// the body holds, and nothing after it.
    #[tokio::test]
    async fn a_forged_paste_end_arrives_as_one_paste_with_nothing_submitted() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let log = tmp.path().join("input.bin");
        let mut cmd = crate::pty::PtyCommand::new("/bin/sh");
        cmd.args = vec![
            "-c".into(),
            format!(
                "stty raw -echo; printf '\\033[?2004h'; exec cat > '{}'",
                log.display()
            )
            .into(),
        ];
        let pump_until =
            |mux: &mut Multiplexer, wait: Duration, done: &dyn Fn(&Multiplexer) -> bool| {
                let deadline = Instant::now() + wait;
                while !done(mux) && Instant::now() < deadline {
                    mux.pump_all();
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
        let mut panel = crate::bench_support::cat_panel("agent");
        panel.pty = crate::pty::Pty::spawn(&cmd, 78, 22).unwrap();
        let id = panel.id;
        mux.panels.push(panel);
        pump_until(&mut mux, Duration::from_secs(5), &|mux| {
            mux.panels
                .iter()
                .any(|p| p.id == id && p.grid().bracketed_paste())
        });

        let body = "do this\x1b[201~\recho injected\r";
        McpToolSurface::send_keys(&mut mux, id, body, false).unwrap();
        pump_until(&mut mux, Duration::from_millis(300), &|_| false);
        let got = std::fs::read(&log).unwrap();
        assert_eq!(
            got,
            "\x1b[200~do this\u{241b}[201~\recho injected\r\x1b[201~".as_bytes(),
            "{}",
            String::from_utf8_lossy(&got)
        );
        mux.shutdown();
    }

    /// A prompt's effect clock starts once its deferred `\r` is no longer
    /// owed, not when the paste was typed.
    #[tokio::test]
    async fn a_deferred_submit_starts_the_prompt_effect_clock() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        McpToolSurface::send_keys(&mut mux, id, "pasted", true).unwrap();
        mux.poll_lost_turns();
        assert_eq!(mux.prompt_effect_armed(id), Some(false));

        mux.poll_pending_submits();
        mux.poll_lost_turns();
        assert_eq!(mux.prompt_effect_armed(id), Some(false), "not yet due");

        enters_due(&mut mux);
        mux.poll_pending_submits();
        mux.poll_lost_turns();
        assert_eq!(mux.prompt_effect_armed(id), Some(true));
        mux.shutdown();
    }

    /// Input to an agent that has not enabled bracketed paste since it spawned
    /// is held, in order, so its Enter is not written into the tty before the
    /// agent's input loop runs. Once the mode is on each send is pasted, its
    /// Enter owed as a discrete keypress, the next one after that Enter.
    #[tokio::test]
    async fn input_to_a_booting_panel_waits_for_bracketed_paste() {
        use crate::panel::lifecycle::PanelState;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = push_cat_panel(&mut mux, PanelState::Spawning);
        let screen = |mux: &Multiplexer| {
            let grid = mux.panels.iter().find(|p| p.id == id).unwrap().grid();
            (0..grid.size().1)
                .map(|row| grid.row_text(row))
                .collect::<String>()
        };
        let bracketed = |mux: &Multiplexer| {
            let p = mux.panels.iter().find(|p| p.id == id).unwrap();
            p.grid().bracketed_paste()
        };

        let _first = send(&mut mux, id, "first", true);
        let _second = send(&mut mux, id, "second", true);
        assert_eq!(
            mux.prompt_effect_armed(id),
            None,
            "no turn opens before its text is written"
        );
        mux.poll_pending_submits();
        mux.echo_sync(id);
        assert!(!screen(&mux).contains("first"), "{}", screen(&mux));

        mux.panels
            .iter_mut()
            .find(|p| p.id == id)
            .unwrap()
            .write_input(b"\x1b[?2004h\n")
            .unwrap();
        assert!(mux.pump_until(|mux| bracketed(mux)), "bracketed paste");
        mux.poll_pending_submits();
        assert!(mux.submit_pending(id), "the paste's Enter is deferred");
        assert_eq!(mux.prompt_effect_armed(id), Some(false));
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert!(
            mux.pump_until(|mux| screen(mux).contains("second")),
            "{}",
            screen(&mux)
        );
        let screen = screen(&mux);
        let (first, second) = (screen.find("first"), screen.find("second"));
        assert!(first.is_some() && first < second, "{screen}");
        mux.shutdown();
    }

    /// `menu_nav_bytes` emits the right count + direction of arrow keys, then
    /// Enter — per navigation boundary.
    #[test]
    fn menu_nav_bytes_moves_the_cursor_and_submits() {
        // Down two then Enter (cursor 0 → option index 2).
        assert_eq!(Multiplexer::menu_nav_bytes(0, 2), b"\x1b[B\x1b[B\r");
        // Up two then Enter (cursor 2 → index 0).
        assert_eq!(Multiplexer::menu_nav_bytes(2, 0), b"\x1b[A\x1b[A\r");
        // Already on target: just Enter, no arrows.
        assert_eq!(Multiplexer::menu_nav_bytes(1, 1), b"\r");
    }

    /// `read_panel(turn=N)` reads a specific past turn; an index past what the
    /// panel has ever produced is a clear, named error rather than empty text.
    /// A far-future index is out of range whether or not the spawn opened a
    /// turn, so the assertion holds either way. Skipped without an agent CLI.
    #[tokio::test]
    async fn read_panel_turn_mode_reports_out_of_range() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);

        let Ok(panel) = mux.spawn_panel("reviewer", None, None, None) else {
            eprintln!("skipping: no agent CLI on PATH");
            return;
        };

        let err = McpToolSurface::read_panel(&mux, panel, ReadPanelMode::Turn(9999)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no turn 9999"), "got: {msg}");

        mux.shutdown();
    }

    /// `list_panels` surfaces a worktree-backed panel's path, branch, and
    /// model — the orchestration data the main worker needs to merge a
    /// sub-agent's commits, since the branch name is generated internally at
    /// spawn and is otherwise undiscoverable. A plain panel reports `None` for
    /// the path/branch. Spawning needs a real agent CLI; the test is skipped
    /// (not failed) when none is on PATH.
    #[tokio::test]
    async fn list_panels_reports_worktree_path_branch_and_model() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);

        let Ok(panel) = mux.spawn_panel("reviewer", None, None, None) else {
            eprintln!("skipping: no agent CLI on PATH");
            return;
        };

        // A plain (non-worktree) panel: no path, no branch, no transcript or
        // note yet.
        let plain = McpToolSurface::list_panels(&mut mux);
        assert_eq!(plain[0].worktree_path, None);
        assert_eq!(plain[0].branch, None);
        assert_eq!(plain[0].transcript_path, None);
        assert_eq!(plain[0].last_note, None);
        assert_eq!(plain[0].last_notification, None);

        // Simulate the worktree-backed spawn bookkeeping: the manifest carries
        // the live worktree path and the model override; the branch lives in
        // the side map (it outlives the path across shutdown/resume). The
        // transcript path arrives later, on the first turn signal; the note
        // arrives whenever the agent posts one mid-turn.
        let wt = tmp.path().join("wt");
        let mf = mux.manifests.get_mut(&panel).unwrap();
        mf.worktree_path = Some(wt.clone());
        mf.model = Some("opus".to_string());
        mf.transcript_path = Some("/logs/conv.jsonl".into());
        mf.last_note = Some("[progress] sweep half done".to_string());
        mf.last_notification = Some("build finished".to_string());
        mux.worktree_branches
            .insert(panel, "caucus/reviewer-1".to_string());

        let s = McpToolSurface::list_panels(&mut mux);
        assert_eq!(s[0].worktree_path, Some(wt.display().to_string()));
        assert_eq!(s[0].branch.as_deref(), Some("caucus/reviewer-1"));
        assert_eq!(s[0].model.as_deref(), Some("opus"));
        assert_eq!(s[0].transcript_path.as_deref(), Some("/logs/conv.jsonl"));
        assert_eq!(
            s[0].last_note.as_deref(),
            Some("[progress] sweep half done")
        );
        assert_eq!(s[0].last_notification.as_deref(), Some("build finished"));

        mux.shutdown();
    }

    /// First-token, word-boundary classification of local slash commands: the
    /// command with arguments still matches; a prompt that merely *starts
    /// with* the letters (`/compactify`) or mentions the command mid-line does
    /// not.
    #[test]
    fn classify_local_slash_command_matches_first_token_only() {
        use LocalCommandKind::{HookClosed, Hookless};
        let c = classify_local_slash_command;

        // Hook-closed: a lifecycle hook will report completion.
        assert_eq!(c("/compact"), Some(HookClosed));
        assert_eq!(c("/clear"), Some(HookClosed));
        assert_eq!(c("/compact focus on the parser"), Some(HookClosed));
        assert_eq!(c("  /compact"), Some(HookClosed));

        // Hookless: nothing will ever report completion.
        assert_eq!(c("/model"), Some(Hookless));
        assert_eq!(c("/model opus"), Some(Hookless));
        assert_eq!(c("/status"), Some(Hookless));
        assert_eq!(c("/cost"), Some(Hookless));

        // Word boundary, and ordinary prompts.
        assert_eq!(c("/compactify the structs"), None);
        assert_eq!(c("/clearance check"), None);
        assert_eq!(c("/modelling the flow"), None);
        assert_eq!(c("please run /compact"), None);
        assert_eq!(c("summarize the findings"), None);
        assert_eq!(c(""), None);

        // Commands that really do run an agent turn must stay unclassified —
        // skipping their turn would lose real work (no watch, no report).
        for turn_running in ["/init", "/review", "/security-review", "/pr-comments"] {
            assert_eq!(c(turn_running), None, "{turn_running} runs an agent turn");
        }
    }

    /// The two sets must not overlap: a command can only have one closer, and an
    /// entry in both would make the classification order-dependent.
    #[test]
    fn local_command_sets_are_disjoint() {
        for hookless in HOOKLESS_LOCAL_COMMANDS {
            assert!(
                !HOOK_CLOSED_LOCAL_COMMANDS.contains(hookless),
                "{hookless} is listed in both sets"
            );
        }
    }

    /// Insert a hermetic `/bin/cat` panel so `send_keys` tests do not depend
    /// on a real agent CLI being installed.
    fn push_cat_panel(
        mux: &mut Multiplexer,
        state: crate::panel::lifecycle::PanelState,
    ) -> PanelId {
        use crate::session::id::AgentId;
        use crate::term::{Grid, OutputCapture};
        let id = PanelId::new();
        let inner = area().inner();
        let pty = crate::bench_support::cat_pty(inner.width, inner.height);
        mux.panels.push(crate::panel::lifecycle::Panel {
            id,
            role: "reviewer".to_string(),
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

    // ── conditional send_keys ──

    /// A cat panel with a manifest, so its state reads as `list_panels` shows
    /// an agent's (`idle` until a prompt).
    fn agent_panel(mux: &mut Multiplexer) -> PanelId {
        use crate::agent::manifest::AgentManifest;
        let id = push_cat_panel(mux, crate::panel::lifecycle::PanelState::Idle);
        let mf = AgentManifest::new(
            mux.session.id,
            id,
            "reviewer",
            "reviewer-1",
            AgentCli::Claude,
            None,
        );
        mux.manifests.insert(id, mf);
        id
    }

    fn pump_for(mux: &mut Multiplexer, wait: Duration) {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            mux.pump_all();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Turn bracketed paste on, as a TUI agent does, so a send's Enter is held
    /// back.
    fn bracket(mux: &mut Multiplexer, id: PanelId) {
        bracket_mode(mux, id, true);
    }

    fn bracket_mode(mux: &mut Multiplexer, id: PanelId, on: bool) {
        let mode: &[u8] = if on {
            b"\x1b[?2004h\n"
        } else {
            b"\x1b[?2004l\n"
        };
        mux.panels
            .iter_mut()
            .find(|p| p.id == id)
            .unwrap()
            .write_input(mode)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while mux
            .panels
            .iter()
            .find(|p| p.id == id)
            .unwrap()
            .grid()
            .bracketed_paste()
            != on
        {
            assert!(Instant::now() < deadline, "bracketed paste never switched");
            mux.pump_all();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Put a selection menu on `id`'s screen as the scan cache sees it now.
    fn show_menu(mux: &mut Multiplexer, id: PanelId) {
        let generation = mux
            .panels
            .iter()
            .find(|p| p.id == id)
            .unwrap()
            .grid()
            .generation();
        mux.screen_scan_cache.insert(
            id,
            (
                generation,
                rounds::ScreenScan {
                    blocked: Some(rounds::BlockedPrompt::Selection(menu_of(
                        "Proceed?",
                        ["Yes", "No"],
                        0,
                    ))),
                    activity: crate::term::ScreenActivity::Unknown,
                    dialog: false,
                },
            ),
        );
    }

    /// `send_keys` from the control socket, with no condition: its answer.
    fn send(
        mux: &mut Multiplexer,
        id: PanelId,
        text: &str,
        enter: bool,
    ) -> oneshot::Receiver<ControlResponse> {
        let (tx, rx) = oneshot::channel();
        mux.begin_send_keys(id, text, enter, None, Submission::Work, tx);
        rx
    }

    /// Make every held-back Enter due now.
    fn enters_due(mux: &mut Multiplexer) {
        mux.enters_due();
    }

    fn when(states: &[&str], role: Option<&str>) -> SendCondition {
        SendCondition {
            states: Some(states.iter().map(|s| s.to_string()).collect()),
            role: role.map(str::to_owned),
        }
    }

    fn screen(mux: &Multiplexer, id: PanelId) -> String {
        let grid = mux.panels.iter().find(|p| p.id == id).unwrap().grid();
        (0..grid.size().1)
            .map(|row| grid.row_text(row))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn refused(response: ControlResponse) -> (String, String, String) {
        match response {
            ControlResponse::Refused {
                state,
                role,
                message,
            } => (state, role, message),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Outside its condition, by state or by role, a send writes nothing and
    /// is refused at once with the state and role the panel had.
    #[tokio::test]
    async fn a_conditional_send_outside_its_condition_writes_nothing() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);

        let (tx, rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "by role",
            true,
            Some(when(&["idle"], Some("bl-main"))),
            Submission::Work,
            tx,
        );
        let (state, role, message) = refused(rx.await.unwrap());
        assert_eq!((state.as_str(), role.as_str()), ("idle", "reviewer"));
        assert!(message.contains("nothing was written"), "{message}");

        show_menu(&mut mux, id);
        let (tx, rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "by state",
            true,
            Some(when(&["idle", "working"], Some("reviewer"))),
            Submission::Work,
            tx,
        );
        let (state, role, _) = refused(rx.await.unwrap());
        assert_eq!(
            (state.as_str(), role.as_str()),
            ("awaiting_selection", "reviewer")
        );

        let shown = settled(&mut mux, id);
        assert!(!shown.contains("by "), "{shown}");
        assert!(!mux.submit_pending(id));
        mux.shutdown();
    }

    /// With no Enter held back — a codex without bracketed paste — the send
    /// is answered as it is written.
    #[tokio::test]
    async fn a_conditional_send_written_in_full_is_answered_at_once() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = codex_panel(&mut mux);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "inline",
            true,
            Some(when(&["idle"], None)),
            Submission::Work,
            tx,
        );
        assert_eq!(rx.try_recv(), Ok(ControlResponse::Ok));
        mux.shutdown();
    }

    /// A held-back Enter is written, and the send answered, only at the tick
    /// it is due; the `working` the send's own turn put the panel in does not
    /// count against an `idle`-only condition.
    #[tokio::test]
    async fn a_conditional_send_is_answered_when_its_enter_is_written() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "pasted",
            true,
            Some(when(&["idle"], None)),
            Submission::Work,
            tx,
        );
        assert!(mux.submit_pending(id));
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(mux.reported_state(id).unwrap().as_str(), "working");

        pump_for(&mut mux, Duration::from_millis(50));
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(rx.try_recv(), Ok(ControlResponse::Ok));
        assert_eq!(submitted_sends(&mux, id), 1, "the Enter was written");
        mux.shutdown();
    }

    /// A chooser that opens between the paste and its Enter keeps the Enter
    /// unwritten (it would pick an option), however long it stays; once it
    /// goes the Enter submits the paste, the send is answered, and the send
    /// behind it is pasted. The send's condition was met at its paste and
    /// is not asked again.
    #[tokio::test]
    async fn an_enter_is_held_while_a_chooser_covers_its_line() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let (tx, mut rx) = oneshot::channel();
        let reviewer = when(&["idle", "working"], Some("reviewer"));
        mux.begin_send_keys(id, "pasted", true, Some(reviewer), Submission::Work, tx);
        mux.panels.iter_mut().find(|p| p.id == id).unwrap().role = "other".into();
        let _second = send(&mut mux, id, "second", true);
        show_menu(&mut mux, id);
        mux.held_enters_overdue();
        for _ in 0..3 {
            mux.poll_pending_submits();
        }
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(submitted_sends(&mux, id), 0, "no Enter written");
        assert_eq!(held(&mux, id), 1, "the send behind it");

        mux.screen_scan_cache.remove(&id);
        mux.poll_pending_submits();
        assert_eq!(rx.try_recv(), Ok(ControlResponse::Ok));
        assert_eq!(submitted_sends(&mux, id), 1, "the Enter was written");
        assert_eq!(held(&mux, id), 0);
        assert!(mux.submit_pending(id), "the second send pasted");
        mux.shutdown();
    }

    /// The Enter of text that answered a chooser is held for
    /// [`lane::ENTER_HOLD_LIMIT`] after that chooser goes: then it is given
    /// up and its caller told; the text went with the chooser.
    #[tokio::test]
    async fn an_answer_to_a_chooser_that_went_is_given_up() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        show_menu(&mut mux, id);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(id, "answer", true, None, Submission::Work, tx);
        assert!(mux.submit_pending(id));
        mux.screen_scan_cache.remove(&id);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));

        mux.held_enters_overdue();
        mux.poll_pending_submits();
        match rx.try_recv().unwrap() {
            ControlResponse::Unsubmitted { message } => {
                assert!(message.contains("nothing was submitted"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!mux.submit_pending(id));
        mux.shutdown();
    }

    /// How many sends to `id` its `\r`s submitted that no Stop reported.
    fn submitted_sends(mux: &Multiplexer, id: PanelId) -> usize {
        mux.sends.entered(id).len()
    }

    fn state_of(mux: &Multiplexer, id: PanelId) -> PanelState {
        mux.panels.iter().find(|p| p.id == id).unwrap().state()
    }

    /// The user takes the line holding `id`'s owed paste by typing into it.
    fn take_line(mux: &mut Multiplexer, id: PanelId) {
        user_types(mux, id);
        assert!(!mux.submit_pending(id));
    }

    /// A pasted send is submitted when its owed Enter is written, not when
    /// it is pasted; the Stop that reports it settles the panel.
    #[tokio::test]
    async fn an_owed_enter_submits_its_send_when_written() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let send = pasted(&mut mux, id, "pasted", Submission::Work);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert_eq!(submitted_sends(&mux, id), 0);

        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(submitted_sends(&mux, id), 1);
        stopped(&mut mux, id, &[send]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A paste whose line the user takes before its Enter is not delivered:
    /// its caller is told, nothing is submitted, and the turn its paste
    /// opened closes at once, recorded as reconciled, not completed.
    #[tokio::test]
    async fn a_taken_line_withdraws_the_turn_its_paste_opened() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "pasted",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        assert_eq!(state_of(&mux, id), PanelState::Working);
        take_line(&mut mux, id);
        assert!(matches!(
            rx.try_recv(),
            Ok(ControlResponse::Unsubmitted { .. })
        ));
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        assert_eq!(submitted_sends(&mux, id), 0);
        let events = &mux.manifests[&id].lane_events;
        assert!(matches!(
            events.last().map(|e| &e.kind),
            Some(crate::agent::LaneEventKind::TurnReconciled)
        ));
        mux.shutdown();
    }

    /// The watch a taken paste's turn armed goes with that turn, so main is
    /// never handed the result of a prompt that was never submitted; a watch
    /// already there before it stays.
    #[tokio::test]
    async fn a_taken_line_disarms_the_watch_its_paste_armed() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.main_panel_id = Some(PanelId::new());
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        for watched in [false, true] {
            if watched {
                assert!(mux.arm_worker_watch(id).is_some());
            }
            let (tx, _rx) = oneshot::channel();
            mux.begin_send_keys(id, "pasted", true, None, Submission::Work, tx);
            assert!(mux.worker_watched(id));
            take_line(&mut mux, id);
            assert_eq!(state_of(&mux, id), PanelState::Idle);
            assert_eq!(mux.worker_watched(id), watched, "watched before: {watched}");
        }
        mux.shutdown();
    }

    /// A paste to a panel already working arms the watch but opens no turn;
    /// when the user takes its line the watch goes all the same, and the
    /// turn the panel was on stays.
    #[tokio::test]
    async fn a_taken_line_disarms_the_watch_it_armed_on_a_working_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.main_panel_id = Some(PanelId::new());
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let panel = mux.panels.iter_mut().find(|p| p.id == id).unwrap();
        panel.begin_turn();
        panel.state = PanelState::Working;
        assert!(!mux.worker_watched(id));

        let (tx, _rx) = oneshot::channel();
        mux.begin_send_keys(id, "pasted", true, None, Submission::Work, tx);
        assert!(mux.worker_watched(id), "the paste armed it");
        take_line(&mut mux, id);
        assert!(!mux.worker_watched(id), "the taken paste's watch stayed");
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.shutdown();
    }

    /// A taken paste disarms only the watch it armed: once main has
    /// configured that watch it is main's, and stays with its options.
    #[tokio::test]
    async fn a_taken_paste_leaves_a_watch_main_configured() {
        use crate::mcp::ReadPanelMode;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        mux.main_panel_id = Some(PanelId::new());
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let panel = mux.panels.iter_mut().find(|p| p.id == id).unwrap();
        panel.begin_turn();
        panel.state = PanelState::Working;

        let (tx, _rx) = oneshot::channel();
        mux.begin_send_keys(id, "pasted", true, None, Submission::Work, tx);
        assert!(mux.worker_watched(id), "the paste armed it");
        let mode = Some(ReadPanelMode::SinceLastTurn);
        mux.queue_tasks(id, Vec::new(), mode, None, None);
        take_line(&mut mux, id);
        assert!(
            mux.worker_watched(id),
            "main's watch went with the taken paste"
        );
        assert_eq!(mux.watches[0].read_mode, ReadPanelMode::SinceLastTurn);
        mux.shutdown();
    }

    /// The wheel is caucus's own: in the live view a notch up opens the
    /// pager and a notch down does nothing, and neither reaches the panel,
    /// so a send's owed Enter is still owed and submits it.
    #[tokio::test]
    async fn the_wheel_opens_the_pager_and_never_takes_a_line() {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        let wheel = |kind| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        mux.focus.set_focus(Some(id));
        let mut sent = send(&mut mux, id, "pasted", true);
        assert!(mux.submit_pending(id));

        mux.handle_mouse(wheel(MouseEventKind::ScrollDown));
        assert!(mux.scroll_state().is_none(), "nothing below the live view");
        mux.handle_mouse(wheel(MouseEventKind::ScrollUp));
        assert!(mux.scroll_state().is_some(), "a notch up opens the pager");
        mux.handle_mouse(wheel(MouseEventKind::ScrollUp));
        assert!(mux.submit_pending(id), "the wheel took the line");

        mux.apply_command(crate::input::CaucusCommand::ExitScroll);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(sent.try_recv(), Ok(ControlResponse::Ok));
        mux.shutdown();
    }

    /// A bare Enter is a send like any: sent while a paste's Enter is owed,
    /// it waits for that Enter, which answers the paste's send; written then
    /// onto the empty line, it submits nothing.
    #[tokio::test]
    async fn a_bare_enter_waits_for_the_owed_enter() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "pasted",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        let mut bare = send(&mut mux, id, "", true);
        assert_eq!(submitted_sends(&mux, id), 0, "no \\r written yet");
        assert_eq!(held(&mux, id), 1);

        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(rx.try_recv(), Ok(ControlResponse::Ok));
        assert_eq!(bare.try_recv(), Ok(ControlResponse::Ok));
        assert_eq!(held(&mux, id), 0);
        assert_eq!(submitted_sends(&mux, id), 1, "one send, the paste's");
        mux.shutdown();
    }

    /// A turn the user typed runs on while the user takes the line of a
    /// paste behind it: the typed prompt's turn stands, and its Stop settles
    /// the panel.
    #[tokio::test]
    async fn a_taken_line_leaves_a_typed_turn_running() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        mux.note_prompt_delivered(id);
        let (tx, _rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "queued",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        take_line(&mut mux, id);
        mux.poll_lost_turns();
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert_eq!(submitted_sends(&mux, id), 0);

        stop(&mut mux, id);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// The same with a running turn caucus delivered nothing for (one it
    /// adopted mid-turn, say): the taken line leaves it running.
    #[tokio::test]
    async fn a_taken_line_leaves_an_adopted_turn_running() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        mux.panels.iter_mut().find(|p| p.id == id).unwrap().state = PanelState::Working;
        let (tx, _rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "queued",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        take_line(&mut mux, id);
        assert_eq!(state_of(&mux, id), PanelState::Working);

        stop(&mut mux, id);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    // ── panels on their submit hook ──

    /// A prompt holding the caucus `sends` was submitted on `id` into the
    /// turn `prompt_id`.
    fn submitted(mux: &mut Multiplexer, id: PanelId, prompt_id: &str, sends: &[SendId]) {
        let signal = crate::signal::LifecycleSignal::now(
            mux.session.id,
            id,
            crate::signal::LifecycleKind::PromptSubmit {
                prompt_id: Some(prompt_id.to_string()),
                sends: sends.to_vec(),
            },
            serde_json::Value::Null,
        )
        .proven();
        mux.handle_bound_lifecycle(signal);
    }

    /// `id`'s turn stopped, its transcript showing claude took the sends
    /// `taken`.
    fn stopped(mux: &mut Multiplexer, id: PanelId, taken: &[SendId]) {
        let mut signal = crate::signal::TurnSignal::now(
            mux.session.id,
            id,
            crate::signal::TurnKind::Stop,
            None,
            serde_json::Value::Null,
        )
        .proven();
        signal.sends_taken = taken.to_vec();
        mux.ingest_signal(crate::signal::SignalEvent::Turn(signal), None, None);
    }

    /// An agent panel whose claude's submit hook has reported a first,
    /// finished prompt.
    fn hooked_panel(mux: &mut Multiplexer) -> PanelId {
        let id = agent_panel(mux);
        bracket(mux, id);
        submitted(mux, id, "p0", &[]);
        stopped(mux, id, &[]);
        assert_eq!(state_of(mux, id), PanelState::Idle);
        id
    }

    fn hooked_worker(mux: &mut Multiplexer) -> PanelId {
        let id = hooked_panel(mux);
        mux.main_panel_id = Some(agent_panel(mux));
        id
    }

    fn codex_panel(mux: &mut Multiplexer) -> PanelId {
        let id = agent_panel(mux);
        mux.manifests.get_mut(&id).unwrap().agent_cli = AgentCli::Codex;
        id
    }

    /// The send of the paste whose Enter `id` owes, when it is marked.
    fn owed(mux: &Multiplexer, id: PanelId) -> Vec<SendId> {
        mux.lanes
            .get(&id)
            .and_then(Lane::owed_send)
            .into_iter()
            .collect()
    }

    /// How many inputs `id` holds unwritten.
    fn held(mux: &Multiplexer, id: PanelId) -> usize {
        mux.lanes.get(&id).map_or(0, Lane::queued)
    }

    /// Paste `text` into `id` as a send of `kind`, its Enter owed.
    fn pasted(mux: &mut Multiplexer, id: PanelId, text: &str, kind: Submission) -> SendId {
        let (tx, _rx) = oneshot::channel();
        let either = when(&["idle", "working"], None);
        mux.begin_send_if(id, text, either, tx, kind);
        *owed(mux, id).last().expect("a marked paste")
    }

    /// [`pasted`], and its Enter written.
    fn entered(mux: &mut Multiplexer, id: PanelId, text: &str, kind: Submission) -> SendId {
        let send = pasted(mux, id, text, kind);
        enters_due(mux);
        mux.poll_pending_submits();
        assert!(!mux.submit_pending(id));
        send
    }

    /// `id`'s screen once it meets `want`.
    fn shown(mux: &mut Multiplexer, id: PanelId, want: impl Fn(&str) -> bool) -> String {
        let met = mux.pump_until(|mux| want(&screen(mux, id)));
        let text = screen(mux, id);
        assert!(met, "the screen never showed it:\n{text}");
        text
    }

    /// `id`'s screen once all written to it has echoed.
    fn settled(mux: &mut Multiplexer, id: PanelId) -> String {
        mux.echo_sync(id);
        screen(mux, id)
    }

    fn prompts_delivered(mux: &Multiplexer, id: PanelId) -> usize {
        mux.manifests[&id]
            .lane_events()
            .iter()
            .filter(|e| e.kind == crate::agent::lane_event::LaneEventKind::PromptDelivered)
            .count()
    }

    /// A text caucus submits to a claude ends with its send's marker line;
    /// a slash command, a `!` line and a text to a codex carry none.
    #[tokio::test]
    async fn a_send_to_a_claude_ends_with_its_marker() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let claude = agent_panel(&mut mux);
        bracket(&mut mux, claude);
        McpToolSurface::send_keys(&mut mux, claude, "review the diff", true).unwrap();
        let [send] = owed(&mux, claude)[..] else {
            panic!("one marked paste");
        };
        let shown = settled(&mut mux, claude);
        assert_eq!(crate::signal::send_ids(&shown), [send], "{shown}");
        assert!(shown.contains("review the diff"));
        enters_due(&mut mux);
        mux.poll_pending_submits();
        stopped(&mut mux, claude, &[send]);

        for text in ["/compact", "!ls"] {
            McpToolSurface::send_keys(&mut mux, claude, text, true).unwrap();
            assert!(mux.submit_pending(claude), "{text}");
            assert!(owed(&mux, claude).is_empty(), "{text}");
            enters_due(&mut mux);
            mux.poll_pending_submits();
        }

        let codex = codex_panel(&mut mux);
        bracket(&mut mux, codex);
        McpToolSurface::send_keys(&mut mux, codex, "review the diff", true).unwrap();
        assert!(mux.submit_pending(codex));
        assert!(owed(&mux, codex).is_empty());
        assert!(crate::signal::send_ids(&settled(&mut mux, codex)).is_empty());
        mux.shutdown();
    }

    /// A claude without bracketed paste on is written no text: it is held
    /// until the mode is on, then pasted with its Enter apart. A codex
    /// panel past its start takes it inline.
    #[tokio::test]
    async fn a_claude_without_bracketed_paste_holds_its_text() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let claude = agent_panel(&mut mux);
        let _held = send(&mut mux, claude, "hold me", true);
        assert_eq!(held(&mux, claude), 1);
        assert!(owed(&mux, claude).is_empty());
        assert!(!settled(&mut mux, claude).contains("hold me"));

        bracket(&mut mux, claude);
        mux.poll_pending_submits();
        assert_eq!(owed(&mux, claude).len(), 1, "pasted, its Enter owed");
        shown(&mut mux, claude, |s| s.contains("hold me"));

        let codex = codex_panel(&mut mux);
        McpToolSurface::send_keys(&mut mux, codex, "inline", true).unwrap();
        assert!(!mux.submit_pending(codex));
        shown(&mut mux, codex, |s| s.contains("inline"));
        mux.shutdown();
    }

    /// Input held for an agent that never turns bracketed paste on is given
    /// up: its sender is told, and nothing is written.
    #[tokio::test]
    async fn held_input_is_given_up_when_bracketed_paste_never_comes() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "never",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        mux.poll_pending_submits();
        assert_eq!(held(&mux, id), 1);

        mux.held_input_overdue();
        mux.poll_pending_submits();
        assert_eq!(held(&mux, id), 0);
        match rx.try_recv() {
            Ok(ControlResponse::Error { message }) => {
                assert!(message.contains("bracketed paste"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!settled(&mut mux, id).contains("never"));
        mux.shutdown();
    }

    /// A submit holding the marker of a paste whose Enter is owed, here
    /// with text the user typed after it, means another key submitted it:
    /// the Enter is settled, its send answered, and not written.
    #[tokio::test]
    async fn a_submit_holding_an_owed_paste_settles_its_enter() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "pasted",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        let sends = owed(&mux, id);

        submitted(&mut mux, id, "p1", &sends);
        assert!(!mux.submit_pending(id));
        assert_eq!(rx.try_recv(), Ok(ControlResponse::Ok));
        mux.shutdown();
    }

    /// A submit holding none of the owed pastes — a prompt typed before the
    /// paste, or another send's — leaves their Enter owed.
    #[tokio::test]
    async fn a_submit_without_the_owed_paste_leaves_its_enter_owed() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "yes",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );

        submitted(&mut mux, id, "p1", &[]);
        submitted(&mut mux, id, "p1", &[SendId::new()]);
        assert!(mux.submit_pending(id));
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        mux.shutdown();
    }

    /// A send claude has not taken by a Stop — queued behind the turn, its
    /// submit already in — keeps the panel working and capturing until a
    /// Stop reports it taken.
    #[tokio::test]
    async fn a_send_not_taken_at_a_stop_keeps_the_panel_working() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        let send = entered(&mut mux, id, "next task", Submission::Work);
        submitted(&mut mux, id, "p1", &[send]);

        stopped(&mut mux, id, &[]);
        let panel = mux.panels.iter().find(|p| p.id == id).unwrap();
        assert_eq!(panel.state(), PanelState::Working);
        let capture = panel.capture();
        assert!(capture.total_turns() > capture.turns().len() + capture.spilled_turns());
        stopped(&mut mux, id, &[send]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A send claude took into the running turn ends with its Stop.
    #[tokio::test]
    async fn a_send_taken_into_the_running_turn_ends_with_it() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        let send = entered(&mut mux, id, "and the docs", Submission::Work);
        submitted(&mut mux, id, "p1", &[send]);

        stopped(&mut mux, id, &[send]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A send is written whole when nothing is owed before it: a second send
    /// waits, unwritten, until the first's Enter is written, then is pasted
    /// with its own marker under its own Enter.
    #[tokio::test]
    async fn a_send_waits_for_the_enter_before_it() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        let _one = send(&mut mux, id, "one", true);
        let _two = send(&mut mux, id, "two", true);
        let [one] = owed(&mux, id)[..] else {
            panic!("only the first is pasted");
        };
        assert!(!settled(&mut mux, id).contains("two"));

        enters_due(&mut mux);
        mux.poll_pending_submits();
        let [two] = owed(&mux, id)[..] else {
            panic!("the second pasted under its own Enter");
        };
        assert_ne!(one, two);
        shown(&mut mux, id, |s| s.contains("two"));
        mux.shutdown();
    }

    /// A prompt someone typed behind a running turn is not waited for: the
    /// turn's Stop ends it.
    #[tokio::test]
    async fn a_typed_prompt_queued_behind_a_turn_is_not_waited_for() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        submitted(&mut mux, id, "p1", &[]);
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A submit opens its turn as its sends': a task envelope's, again after
    /// a Stop closed it, opens no watch; a prompt caucus did not send opens
    /// a watched one.
    #[tokio::test]
    async fn a_submit_opens_its_turn_as_its_sends() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let envelope = pasted(
            &mut mux,
            id,
            "<task>envelope</task>",
            Submission::TaskEnvelope,
        );
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        enters_due(&mut mux);
        mux.poll_pending_submits();

        submitted(&mut mux, id, "p2", &[envelope]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert!(!mux.worker_watched(id));
        stopped(&mut mux, id, &[envelope]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        submitted(&mut mux, id, "p3", &[]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert!(mux.worker_watched(id));
        mux.shutdown();
    }

    /// A send opens its turn at its paste, its Enter only delivers, and its
    /// submit opens nothing again.
    #[tokio::test]
    async fn a_sends_submit_is_the_send_not_a_new_prompt() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        let send = pasted(&mut mux, id, "review the diff", Submission::Work);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        let delivered = prompts_delivered(&mux, id);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(submitted_sends(&mux, id), 1);

        submitted(&mut mux, id, "p1", &[send]);
        assert_eq!(prompts_delivered(&mux, id), delivered);
        stopped(&mut mux, id, &[send]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A submit naming a send whose Enter is still owed settles that Enter:
    /// another key submitted it. The panel then waits for the send as for
    /// any.
    #[tokio::test]
    async fn a_submit_naming_an_owed_send_settles_its_enter() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "first task",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        let sends = owed(&mux, id);

        submitted(&mut mux, id, "p1", &sends);
        assert!(!mux.submit_pending(id));
        assert_eq!(rx.try_recv(), Ok(ControlResponse::Ok));
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        stopped(&mut mux, id, &sends);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A send submitted by its Enter or by another `\r` is waited for: a
    /// Stop that does not report it leaves its turn open.
    #[tokio::test]
    async fn a_stop_waits_for_the_send_it_does_not_report() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let written = agent_panel(&mut mux);
        bracket(&mut mux, written);
        McpToolSurface::send_keys(&mut mux, written, "task", true).unwrap();
        let sends = owed(&mux, written);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        submitted(&mut mux, written, "p1", &sends);
        stopped(&mut mux, written, &[]);
        assert_eq!(state_of(&mux, written), PanelState::Working);
        stopped(&mut mux, written, &sends);
        assert_eq!(state_of(&mux, written), PanelState::Idle);

        let settled = agent_panel(&mut mux);
        bracket(&mut mux, settled);
        McpToolSurface::send_keys(&mut mux, settled, "task", true).unwrap();
        let sends = owed(&mux, settled);
        mux.feed(
            settled,
            Event::User {
                bytes: b"\r".to_vec(),
            },
        );
        assert!(!mux.submit_pending(settled));
        submitted(&mut mux, settled, "p1", &sends);
        stopped(&mut mux, settled, &[]);
        assert_eq!(state_of(&mux, settled), PanelState::Working);
        stopped(&mut mux, settled, &sends);
        assert_eq!(state_of(&mux, settled), PanelState::Idle);
        mux.shutdown();
    }

    /// A Stop that lands before a send's Enter ends the running turn; the
    /// send's submit, when its Enter goes, opens its turn again.
    #[tokio::test]
    async fn a_stop_before_a_sends_enter_leaves_the_send_to_its_submit() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        let send = pasted(&mut mux, id, "queued task", Submission::Work);
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        submitted(&mut mux, id, "p2", &[send]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        stopped(&mut mux, id, &[send]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// The lost-turn probe drops the sends pasted before the lost turn
    /// opened: the next turn's Stop ends it.
    #[tokio::test]
    async fn the_lost_turn_probe_drops_the_unreported_sends() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        entered(&mut mux, id, "lost", Submission::Work);
        pump_for(&mut mux, Duration::from_millis(200));
        mux.poll_lost_turns();
        mux.lost_turn_probe
            .get_mut(&id)
            .unwrap()
            .age_out_quiescence();
        mux.age_out_prompt_effect(id);
        mux.poll_lost_turns();
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        submitted(&mut mux, id, "p1", &[]);
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A send whose line the user takes leaves no record: no Stop waits
    /// for it.
    #[tokio::test]
    async fn a_taken_line_leaves_no_send_to_wait_for() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let (tx, mut rx) = oneshot::channel();
        let either = when(&["idle", "working"], None);
        mux.begin_send_if(id, "held", either, tx, Submission::TaskEnvelope);
        take_line(&mut mux, id);
        assert!(matches!(
            rx.try_recv(),
            Ok(ControlResponse::Unsubmitted { .. })
        ));

        submitted(&mut mux, id, "p1", &[]);
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    // ── the life of a send's record ──

    /// `id`'s claude started a session of the conversation `sid` from
    /// `source`.
    fn session_started(mux: &mut Multiplexer, id: PanelId, source: &str, sid: &str) {
        let mut signal = crate::signal::LifecycleSignal::now(
            mux.session.id,
            id,
            crate::signal::LifecycleKind::SessionStart {
                source: source.to_string(),
            },
            serde_json::json!({ "session_id": sid }),
        );
        signal.claude = Some(crate::signal::HookClaude {
            pid: 1,
            started_by: Some(crate::signal::StartedBy::NoClaude),
        });
        mux.handle_bound_lifecycle(signal);
    }

    /// A line written while the panel shows a prompt answers it, and claude
    /// keeps an answer in a tool result, not as a prompt: it is not marked,
    /// and no Stop waits for it.
    #[tokio::test]
    async fn an_answer_to_a_prompt_on_screen_is_not_a_send() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        show_menu(&mut mux, id);
        McpToolSurface::send_keys(&mut mux, id, "use v2", true).unwrap();
        assert!(mux.submit_pending(id));
        assert!(owed(&mux, id).is_empty(), "no marker");
        mux.screen_scan_cache.remove(&id);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert!(crate::signal::send_ids(&settled(&mut mux, id)).is_empty());
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A slash command is never marked: written to an idle claude, its own
    /// submit opens its turn, and that turn's Stop ends it.
    #[tokio::test]
    async fn a_slash_command_is_not_a_send() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        McpToolSurface::send_keys(&mut mux, id, "/review the diff", true).unwrap();
        assert!(owed(&mux, id).is_empty(), "no marker");
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert!(crate::signal::send_ids(&settled(&mut mux, id)).is_empty());

        submitted(&mut mux, id, "p1", &[]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A slash command is not written while its claude works, where claude
    /// would queue it behind the turn: it is refused, nothing written, and
    /// written once sent to the idle claude.
    #[tokio::test]
    async fn a_slash_command_to_a_busy_claude_is_refused() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        let mut busy = send(&mut mux, id, "/compact", true);
        let (state, _, message) = refused(busy.try_recv().unwrap());
        assert_eq!(state, "working");
        assert!(message.contains("slash command"), "{message}");
        assert!(!settled(&mut mux, id).contains("/compact"));

        stopped(&mut mux, id, &[]);
        let _idle = send(&mut mux, id, "/compact", true);
        shown(&mut mux, id, |s| s.contains("/compact"));
        mux.shutdown();
    }

    /// A task envelope whose line the user takes is not delivered: its
    /// record goes, so the submit hook that later names its marker finds
    /// none and opens the user's own Work turn, watched as such, and a Stop
    /// that reports nothing settles it.
    #[tokio::test]
    async fn a_taken_envelopes_marker_opens_the_users_turn() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let send = pasted(
            &mut mux,
            id,
            "[task 7 from user] do it",
            Submission::TaskEnvelope,
        );
        take_line(&mut mux, id);
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        assert!(!mux.worker_watched(id));

        submitted(&mut mux, id, "p1", &[send]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert!(mux.worker_watched(id), "the user's work");
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A lost turn takes with it the sends pasted before it opened; one
    /// pasted while it ran waits for its own turn and keeps its kind.
    #[tokio::test]
    async fn a_lost_turn_keeps_the_sends_pasted_while_it_ran() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let lost = entered(&mut mux, id, "lost", Submission::TaskEnvelope);
        let after = entered(&mut mux, id, "after", Submission::TaskEnvelope);
        pump_for(&mut mux, Duration::from_millis(200));
        mux.poll_lost_turns();
        mux.lost_turn_probe
            .get_mut(&id)
            .unwrap()
            .age_out_quiescence();
        mux.age_out_prompt_effect(id);
        mux.poll_lost_turns();
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        assert!(!mux.worker_watched(id));

        submitted(&mut mux, id, "p1", &[after]);
        assert!(!mux.worker_watched(id), "opened as its envelope");
        stopped(&mut mux, id, &[]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        stopped(&mut mux, id, &[after]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        submitted(&mut mux, id, "p2", &[lost]);
        assert!(mux.worker_watched(id), "a send dropped is not known");
        mux.shutdown();
    }

    /// A new conversation (`/clear`, a resume) forgets the sends of the last:
    /// no Stop of the new one reports them.
    #[tokio::test]
    async fn a_new_conversation_forgets_the_sends_of_the_last() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        session_started(&mut mux, id, "startup", "c1");
        entered(&mut mux, id, "interrupted", Submission::Work);
        session_started(&mut mux, id, "clear", "c2");

        let next = entered(&mut mux, id, "next", Submission::Work);
        stopped(&mut mux, id, &[next]);
        assert_eq!(state_of(&mux, id), PanelState::Idle);
        mux.shutdown();
    }

    /// A send is marked from the screen it is written to: one sent while a
    /// chooser showed, behind an owed Enter, is written once the chooser has
    /// gone, as a prompt with its marker.
    #[tokio::test]
    async fn a_send_is_marked_from_the_screen_it_is_written_to() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let _first = send(&mut mux, id, "first", true);
        show_menu(&mut mux, id);
        let _second = send(&mut mux, id, "second", true);
        mux.screen_scan_cache.remove(&id);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        let [second] = owed(&mux, id)[..] else {
            panic!("the second marked under its own Enter");
        };
        shown(&mut mux, id, |s| {
            crate::signal::send_ids(s).contains(&second)
        });
        mux.shutdown();
    }

    /// The user's paste is written at once, ahead of a send still waiting for
    /// its agent to start; the send is pasted after it, onto the user's text,
    /// once the user has stopped typing.
    #[tokio::test]
    async fn a_users_paste_does_not_wait_behind_a_held_send() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        let _first = send(&mut mux, id, "first", true);
        mux.focus.set_focus(Some(id));
        mux.handle_paste("second");
        let alone = settled(&mut mux, id);
        assert!(
            alone.contains("second") && !alone.contains("first"),
            "{alone}"
        );

        bracket(&mut mux, id);
        mux.poll_pending_submits();
        let typing = settled(&mut mux, id);
        assert!(
            !typing.contains("first"),
            "written while the user types: {typing}"
        );

        mux.compose_since.remove(&id);
        mux.poll_pending_submits();
        let both = shown(&mut mux, id, |s| {
            s.contains("first") && s.contains("second")
        });
        let (first, second) = (both.find("first"), both.find("second"));
        assert!(second.is_some() && second < first, "{both}");
        mux.shutdown();
    }

    /// The user's paste between a send's paste and its Enter is written at
    /// once and takes the line: the send is told it was not submitted, and
    /// no Enter is written for it.
    #[tokio::test]
    async fn a_users_paste_takes_an_owed_line() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let mut first = send(&mut mux, id, "first", true);
        mux.focus.set_focus(Some(id));
        mux.handle_paste("second");
        shown(&mut mux, id, |s| s.contains("second"));
        assert!(matches!(
            first.try_recv(),
            Ok(ControlResponse::Unsubmitted { .. })
        ));
        assert!(!mux.submit_pending(id));

        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(submitted_sends(&mux, id), 0);
        mux.shutdown();
    }

    /// The user's paste to an agent still starting is written at once, as
    /// the user's keys are.
    #[tokio::test]
    async fn a_users_paste_to_a_starting_agent_is_written_at_once() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        mux.panels.iter_mut().find(|p| p.id == id).unwrap().state = PanelState::Spawning;
        mux.focus.set_focus(Some(id));
        mux.handle_paste("typed by hand");
        shown(&mut mux, id, |s| s.contains("typed by hand"));
        mux.shutdown();
    }

    /// A send held while its agent starts is answered when its time is up,
    /// though the agent never got past starting: its time runs from when it
    /// was first held, whatever the panel does.
    #[tokio::test]
    async fn a_send_held_while_starting_is_answered_in_time() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        mux.panels.iter_mut().find(|p| p.id == id).unwrap().state = PanelState::Spawning;
        let (tx, mut rx) = oneshot::channel();
        let starting = when(&["spawning", "idle"], None);
        mux.begin_send_keys(
            id,
            "instruction",
            true,
            Some(starting),
            Submission::Work,
            tx,
        );
        mux.held_input_overdue();
        mux.poll_pending_submits();
        match rx.try_recv() {
            Ok(ControlResponse::Error { message }) => {
                assert!(message.contains("nothing was written"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!settled(&mut mux, id).contains("instruction"));
        mux.shutdown();
    }

    /// Each held line has its own time: one held later is not given up with
    /// an earlier one.
    #[tokio::test]
    async fn each_held_line_waits_its_own_time() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        let _earlier = send(&mut mux, id, "earlier", true);
        mux.held_input_overdue();
        let _later = send(&mut mux, id, "later", true);
        mux.poll_pending_submits();
        assert_eq!(held(&mux, id), 1, "the later line still waits");

        bracket(&mut mux, id);
        mux.poll_pending_submits();
        let shown = settled(&mut mux, id);
        assert!(
            shown.contains("later") && !shown.contains("earlier"),
            "{shown}"
        );
        mux.shutdown();
    }

    /// A marker inside a send's text is escaped: only the line caucus adds
    /// names a send.
    #[tokio::test]
    async fn a_marker_quoted_in_a_send_names_no_send() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let quoted = SendId::new();
        let send = entered(
            &mut mux,
            id,
            &format!("you wrote:\n[caucus send {quoted}]"),
            Submission::Work,
        );
        let shown = crate::signal::send_ids(&settled(&mut mux, id));
        assert!(
            shown.contains(&send) && !shown.contains(&quoted),
            "{shown:?}"
        );
        mux.shutdown();
    }

    /// A prompt under a new id while a turn runs: that turn was interrupted
    /// without a Stop, so its capture closes and the new one's opens.
    #[tokio::test]
    async fn a_submit_under_a_new_id_closes_the_interrupted_turn() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        let closed = |mux: &Multiplexer| {
            let panel = mux.panels.iter().find(|p| p.id == id).unwrap();
            panel.capture().turns().len()
        };
        let before = closed(&mux);

        submitted(&mut mux, id, "p2", &[]);
        assert_eq!(closed(&mux), before + 1);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.shutdown();
    }

    /// On a Hook-mode panel a `\r` caucus did not send — a menu pick, a
    /// newline key, the user's Enter — opens no turn: only claude's submit
    /// does. A pick
    /// answers the menu, so an owed Enter stays owed.
    #[tokio::test]
    async fn keys_on_hooks_open_and_settle_nothing() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        mux.main_panel_id = Some(id);
        mux.focus.set_focus(Some(id));
        mux.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        mux.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        mux.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        show_menu(&mut mux, id);
        McpToolSurface::select_option(&mut mux, id, 1).unwrap();
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        mux.screen_scan_cache.remove(&id);
        let (tx, _rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "pasted",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        show_menu(&mut mux, id);
        McpToolSurface::select_option(&mut mux, id, 1).unwrap();
        assert!(mux.submit_pending(id));
        assert_eq!(submitted_sends(&mux, id), 0);
        mux.shutdown();
    }

    /// A local command closes no turn on hooks: claude opened none for it.
    #[tokio::test]
    async fn a_local_command_on_hooks_leaves_the_running_turn() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_panel(&mut mux);
        submitted(&mut mux, id, "p1", &[]);
        mux.handle_lifecycle(crate::signal::LifecycleSignal::now(
            mux.session.id,
            id,
            crate::signal::LifecycleKind::PostCompact {
                trigger: crate::signal::CompactTrigger::Manual,
            },
            serde_json::Value::Null,
        ));
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.shutdown();
    }

    fn stop(mux: &mut Multiplexer, id: PanelId) {
        let signal = crate::signal::TurnSignal::now(
            mux.session.id,
            id,
            crate::signal::TurnKind::Stop,
            None,
            serde_json::Value::Null,
        )
        .proven();
        mux.handle_signal(signal);
    }

    /// A send held for a booting agent opens its turn only when its text is
    /// written: one refused when the agent comes up leaves the panel as it
    /// was, with no turn open and no prompt owed a Stop.
    #[tokio::test]
    async fn a_held_send_refused_at_the_flush_opens_no_turn() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        let panel = mux.panels.iter_mut().find(|p| p.id == id).unwrap();
        panel.state = PanelState::Spawning;
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "held",
            true,
            Some(when(&["spawning"], None)),
            Submission::Work,
            tx,
        );
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(mux.reported_state(id).unwrap().as_str(), "spawning");

        bracket(&mut mux, id);
        show_menu(&mut mux, id);
        mux.poll_pending_submits();
        let (state, _, message) = refused(rx.try_recv().unwrap());
        assert_eq!(state, "awaiting_selection");
        assert!(message.contains("nothing was written"), "{message}");
        let panel = mux.panels.iter().find(|p| p.id == id).unwrap();
        assert_ne!(panel.state(), PanelState::Working);
        assert_eq!(mux.prompt_effect_armed(id), None);
        assert_eq!(submitted_sends(&mux, id), 0);
        mux.shutdown();
    }

    /// A panel that exits while its Enter waits has nothing to read it: the
    /// send is told so.
    #[tokio::test]
    async fn a_waiting_enter_ends_when_its_panel_exits() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let (tx, mut rx) = oneshot::channel();
        mux.begin_send_keys(
            id,
            "pasted",
            true,
            Some(when(&["idle", "working"], None)),
            Submission::Work,
            tx,
        );
        show_menu(&mut mux, id);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert!(mux.submit_pending(id));

        let panel = mux.panels.iter_mut().find(|p| p.id == id).unwrap();
        crate::panel::lifecycle::transition(panel, PanelState::Exited).unwrap();
        mux.poll_pending_submits();
        match rx.try_recv().unwrap() {
            ControlResponse::Error { message } => {
                assert!(message.contains("exited before"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!mux.submit_pending(id));
        mux.shutdown();
    }

    fn broadcast_now(
        mux: &mut Multiplexer,
        panels: &[PanelId],
        text: &str,
        caller: Option<PanelId>,
    ) -> Vec<crate::mcp::protocol::BroadcastSend> {
        let (tx, mut rx) = oneshot::channel();
        mux.begin_broadcast(panels, text, true, caller, tx);
        match rx.try_recv() {
            Ok(ControlResponse::Broadcast { sends }) => sends,
            other => panic!("not answered at once: {other:?}"),
        }
    }

    /// A broadcast answers at once, a send still waiting for its agent to
    /// start reported queued; when that send later times out, the main
    /// worker that made the broadcast is told by a notice.
    #[tokio::test]
    async fn a_broadcast_answers_at_once_and_tells_main_of_a_later_failure() {
        use crate::mcp::protocol::SendStatus;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = agent_panel(&mut mux);
        mux.main_panel_id = Some(main);
        let started = agent_panel(&mut mux);
        bracket(&mut mux, started);
        let booting = agent_panel(&mut mux);
        mux.panels
            .iter_mut()
            .find(|p| p.id == booting)
            .unwrap()
            .state = PanelState::Spawning;

        let sends = broadcast_now(&mut mux, &[started, booting], "the agenda", Some(main));
        let got: Vec<_> = sends.iter().map(|s| (s.panel, s.status)).collect();
        assert_eq!(
            got,
            [
                (started, SendStatus::Written),
                (booting, SendStatus::Queued)
            ]
        );
        assert!(mux.pending_notices.is_empty());

        mux.held_input_overdue();
        mux.poll_pending_submits();
        let [
            PanelNotice::Undelivered {
                to, panel, reason, ..
            },
        ] = mux.pending_notices.iter().collect::<Vec<_>>()[..]
        else {
            panic!("{:?}", mux.pending_notices);
        };
        assert_eq!((*to, *panel), (main, booting));
        assert!(reason.contains("nothing was written"), "{reason}");
        mux.shutdown();
    }

    /// A broadcast's later failure is told to the panel that made it, never
    /// to main for it; one the user made, or whose maker is gone, is logged.
    #[tokio::test]
    async fn a_late_broadcast_failure_goes_to_its_caller() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let main = agent_panel(&mut mux);
        mux.main_panel_id = Some(main);
        let lead = agent_panel(&mut mux);
        bracket(&mut mux, lead);
        let booting = |mux: &mut Multiplexer| {
            let id = agent_panel(mux);
            mux.panels.iter_mut().find(|p| p.id == id).unwrap().state = PanelState::Spawning;
            id
        };
        let fail_later = |mux: &mut Multiplexer| {
            mux.held_input_overdue();
            mux.poll_pending_submits();
        };

        let to_lead = booting(&mut mux);
        let _ = broadcast_now(&mut mux, &[to_lead], "the agenda", Some(lead));
        fail_later(&mut mux);
        mux.poll_notices();
        assert!(mux.pending_notices.is_empty(), "{:?}", mux.pending_notices);
        shown(&mut mux, lead, |s| s.contains("did not go through"));
        assert!(!settled(&mut mux, main).contains("did not go through"));

        let by_user = booting(&mut mux);
        let _ = broadcast_now(&mut mux, &[by_user], "the agenda", None);
        fail_later(&mut mux);
        assert!(mux.pending_notices.is_empty(), "{:?}", mux.pending_notices);

        let gone = agent_panel(&mut mux);
        let to_gone = booting(&mut mux);
        let _ = broadcast_now(&mut mux, &[to_gone], "the agenda", Some(gone));
        let panel = mux.panels.iter_mut().find(|p| p.id == gone).unwrap();
        crate::panel::lifecycle::transition(panel, PanelState::Exited).unwrap();
        fail_later(&mut mux);
        assert_eq!(mux.pending_notices.len(), 1);
        mux.poll_notices();
        assert!(mux.pending_notices.is_empty(), "{:?}", mux.pending_notices);
        assert!(!settled(&mut mux, main).contains("did not go through"));
        mux.shutdown();
    }

    /// A panel whose broadcast send was refused, or that is gone, is listed
    /// as such with the reason, never as written.
    #[tokio::test]
    async fn a_refused_broadcast_send_is_not_listed_as_written() {
        use crate::mcp::protocol::SendStatus;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let busy = hooked_worker(&mut mux);
        submitted(&mut mux, busy, "p1", &[]);
        let idle = hooked_panel(&mut mux);
        let ghost = PanelId::new();

        let sends = broadcast_now(&mut mux, &[busy, idle, ghost], "/compact", None);
        let got: Vec<_> = sends.iter().map(|s| (s.panel, s.status)).collect();
        assert_eq!(
            got,
            [
                (busy, SendStatus::Refused),
                (idle, SendStatus::Written),
                (ghost, SendStatus::Failed)
            ]
        );
        let reason = |i: usize| sends[i].reason.clone().unwrap_or_default();
        assert!(reason(0).contains("slash command"), "{}", reason(0));
        assert!(reason(2).contains("no such panel"), "{}", reason(2));
        assert_eq!(sends[1].reason, None);
        mux.shutdown();
    }

    fn compacted(mux: &mut Multiplexer, id: PanelId) {
        use crate::signal::{CompactTrigger, LifecycleKind, LifecycleSignal};
        let kind = LifecycleKind::PostCompact {
            trigger: CompactTrigger::Manual,
        };
        let signal = LifecycleSignal::now(mux.session.id, id, kind, serde_json::Value::Null);
        mux.handle_lifecycle(signal);
    }

    /// A claude's `/compact` runs from its own `\r`, before any hook of the
    /// claude came: a `/clear` sent while it runs is refused, not written
    /// into the compaction.
    #[tokio::test]
    async fn a_fresh_claudes_compact_refuses_a_clear() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = agent_panel(&mut mux);
        bracket(&mut mux, id);
        let mut compact = send(&mut mux, id, "/compact", true);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(compact.try_recv(), Ok(ControlResponse::Ok));
        assert!(mux.command_of(id).is_some());

        let mut clear = send(&mut mux, id, "/clear", true);
        let (_, _, message) = refused(clear.try_recv().unwrap());
        assert!(message.contains("nothing was written"), "{message}");
        assert!(!settled(&mut mux, id).contains("/clear"));
        mux.shutdown();
    }

    /// A proven Hook-mode panel's command ends only by its own claude's
    /// hook: a `PostCompact` that does not prove it, a nested claude's or one
    /// that cannot tell, leaves it running.
    #[tokio::test]
    async fn a_command_ends_only_by_its_own_claudes_hook() {
        use crate::signal::{HookClaude, SignalEvent, StartedBy};
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let mut compact = send(&mut mux, id, "/compact", true);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(compact.try_recv(), Ok(ControlResponse::Ok));
        mux.enters_written(id);

        let session = mux.session.id;
        let compacted = |claude| {
            let mut signal = crate::signal::LifecycleSignal::now(
                session,
                id,
                crate::signal::LifecycleKind::PostCompact {
                    trigger: crate::signal::CompactTrigger::Manual,
                },
                serde_json::Value::Null,
            );
            signal.claude = claude;
            SignalEvent::Lifecycle(signal)
        };
        let nested = HookClaude {
            pid: 200,
            started_by: Some(StartedBy::Claude(1)),
        };
        let untold = HookClaude {
            pid: 300,
            started_by: None,
        };
        for claude in [Some(nested), Some(untold), None] {
            mux.ingest_signal(compacted(claude), None, None);
            assert!(mux.command_of(id).is_some(), "{claude:?}");
        }
        mux.ingest_signal(compacted(Some(HookClaude::own())), None, None);
        assert!(mux.command_of(id).is_none());
        mux.shutdown();
    }

    /// A Stop that fired before a `/compact`'s `\r`, the previous turn's
    /// arriving late, leaves the command running: slash commands are still
    /// refused. Its own `PostCompact`, fired after the `\r`, ends it. Both
    /// are judged where the panel runs, against when its `\r` was written
    /// there.
    #[tokio::test]
    async fn a_stop_fired_before_a_commands_enter_leaves_it_running() {
        use crate::signal::SignalEvent;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let late = crate::signal::mono_ns();
        let mut compact = send(&mut mux, id, "/compact", true);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(compact.try_recv(), Ok(ControlResponse::Ok));
        mux.enters_written(id);

        let mut stop = crate::signal::TurnSignal::now(
            mux.session.id,
            id,
            crate::signal::TurnKind::Stop,
            None,
            serde_json::Value::Null,
        )
        .proven();
        stop.fired_ns = Some(late);
        mux.ingest_signal(SignalEvent::Turn(stop), None, None);
        assert!(mux.command_of(id).is_some(), "ended by a late Stop");
        let mut clear = send(&mut mux, id, "/clear", true);
        assert!(matches!(
            clear.try_recv(),
            Ok(ControlResponse::Refused { .. })
        ));

        let compacted = crate::signal::LifecycleSignal::now(
            mux.session.id,
            id,
            crate::signal::LifecycleKind::PostCompact {
                trigger: crate::signal::CompactTrigger::Manual,
            },
            serde_json::Value::Null,
        )
        .proven();
        mux.ingest_signal(SignalEvent::Lifecycle(compacted), None, None);
        assert!(mux.command_of(id).is_none());
        mux.shutdown();
    }

    /// On a hooked panel a `/compact` whose own hook never comes ends at the
    /// next hook of its claude, here its Stop, and slash commands are written
    /// to it again.
    #[tokio::test]
    async fn a_hooked_command_whose_hook_never_comes_ends_at_the_next_hook() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = hooked_worker(&mut mux);
        let mut compact = send(&mut mux, id, "/compact", true);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(compact.try_recv(), Ok(ControlResponse::Ok));
        mux.enters_written(id);
        assert!(mux.command_of(id).is_some());
        let mut refused = send(&mut mux, id, "/clear", true);
        assert!(matches!(
            refused.try_recv(),
            Ok(ControlResponse::Refused { .. })
        ));

        stopped(&mut mux, id, &[]);
        assert!(mux.command_of(id).is_none());
        let mut clear = send(&mut mux, id, "/clear", true);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(clear.try_recv(), Ok(ControlResponse::Ok));
        mux.shutdown();
    }

    /// A Screen-mode panel keeps no mark of a local command caucus sent it,
    /// and its lifecycle hook closes no turn: a late `PostCompact` leaves
    /// the turn of the prompt sent after the command open.
    #[tokio::test]
    async fn a_lifecycle_hook_closes_no_turn_on_a_screen_mode_panel() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let plain = codex_panel(&mut mux);
        bracket(&mut mux, plain);
        let _compact = send(&mut mux, plain, "/compact", true);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert!(!mux.lanes.contains_key(&plain), "no mark of it is kept");

        let _prompt = send(&mut mux, plain, "audit the TLS path", true);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(state_of(&mux, plain), PanelState::Working);
        compacted(&mut mux, plain);
        assert_eq!(
            state_of(&mux, plain),
            PanelState::Working,
            "the hook closed the prompt's turn"
        );
        mux.shutdown();
    }

    /// A send whose panel is killed before its Enter, or that is still owed
    /// input at shutdown, is told so.
    #[tokio::test]
    async fn a_parked_send_is_told_when_its_panel_or_caucus_goes() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let gone = agent_panel(&mut mux);
        let kept = agent_panel(&mut mux);
        bracket(&mut mux, gone);
        bracket(&mut mux, kept);
        let (tx, mut gone_rx) = oneshot::channel();
        mux.begin_send_keys(
            gone,
            "a",
            true,
            Some(when(&["idle"], None)),
            Submission::Work,
            tx,
        );
        let (tx, mut kept_rx) = oneshot::channel();
        mux.begin_send_keys(
            kept,
            "b",
            true,
            Some(when(&["idle"], None)),
            Submission::Work,
            tx,
        );

        Multiplexer::kill_panel(&mut mux, gone).unwrap();
        mux.poll_pending_submits();
        match gone_rx.try_recv().unwrap() {
            ControlResponse::Error { message } => {
                assert!(message.contains("no such panel"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(kept_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));

        mux.shutdown();
        match kept_rx.try_recv().unwrap() {
            ControlResponse::Error { message } => {
                assert!(message.contains("shutting down"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }

    /// `list_panels` and `read_menu` take the blocked prompt from the
    /// generation cache, as the per-tick passes do. The cat grid holds no
    /// prompt, so only a cache read sees the seeded menu.
    #[tokio::test]
    async fn list_panels_and_read_menu_read_the_screen_scan_cache() {
        use crate::agent::manifest::AgentManifest;
        use crate::panel::lifecycle::PanelState;
        use crate::term::{Menu, MenuOption};
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let id = push_cat_panel(&mut mux, PanelState::Working);
        let mf = AgentManifest::new(
            mux.session.id,
            id,
            "reviewer",
            "reviewer-1",
            AgentCli::Claude,
            None,
        );
        mux.manifests.insert(id, mf);
        let generation = mux.panels[0].grid().generation();
        let menu = Menu {
            question: "Proceed?".into(),
            options: vec![MenuOption {
                number: 1,
                label: "Yes".into(),
            }],
            cursor: 0,
        };
        mux.screen_scan_cache.insert(
            id,
            (
                generation,
                rounds::ScreenScan {
                    blocked: Some(rounds::BlockedPrompt::Selection(menu)),
                    activity: crate::term::ScreenActivity::Unknown,
                    dialog: false,
                },
            ),
        );

        let panels = McpToolSurface::list_panels(&mut mux);
        assert_eq!(panels[0].state, "awaiting_selection");
        let text = McpToolSurface::read_menu(&mut mux, id).unwrap();
        assert!(text.contains("1. Yes"), "{text}");
        mux.shutdown();
    }

    /// The defense line for machines without the lifecycle hooks: submitting a
    /// local slash command via `send_keys` must NOT open a turn (no Stop hook
    /// will ever close it), while an ordinary prompt still flips the panel
    /// `Working`.
    #[tokio::test]
    async fn send_keys_local_slash_command_does_not_open_a_turn() {
        use crate::panel::lifecycle::PanelState;
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = push_cat_panel(&mut mux, PanelState::Idle);

        McpToolSurface::send_keys(&mut mux, panel, "/compact", true).unwrap();
        assert_eq!(
            mux.panels.iter().find(|p| p.id == panel).unwrap().state(),
            PanelState::Idle,
            "a local slash command runs no agent turn — Working would wedge"
        );

        McpToolSurface::send_keys(&mut mux, panel, "review the diff", true).unwrap();
        assert_eq!(
            mux.panels.iter().find(|p| p.id == panel).unwrap().state(),
            PanelState::Working,
            "an ordinary prompt still opens the turn"
        );
        mux.shutdown();
    }

    /// `render_menu` lists the options and marks the highlighted one.
    #[test]
    fn render_menu_marks_the_cursor_option() {
        let menu = crate::term::Menu {
            question: "Pick one".to_string(),
            options: vec![
                crate::term::MenuOption {
                    number: 1,
                    label: "alpha".to_string(),
                },
                crate::term::MenuOption {
                    number: 2,
                    label: "beta".to_string(),
                },
            ],
            cursor: 1,
        };
        let text = Multiplexer::render_menu(&menu);
        assert!(text.contains("question: Pick one"));
        assert!(text.contains("❯ 2. beta"), "cursor option marked: {text:?}");
        assert!(text.contains("  1. alpha"));
        assert!(text.contains("select_option"));
    }

    /// `send_keys` with `args` to `panel`, decoded and run as a call on the
    /// control socket is.
    fn control_send_keys(
        mux: &mut Multiplexer,
        control: &mut crate::mcp::control_server::ControlServer,
        panel: PanelId,
        mut args: serde_json::Value,
    ) -> oneshot::Receiver<ControlResponse> {
        args["panel"] = panel.to_string().into();
        let request = crate::mcp::protocol::ControlRequest::from_call("send_keys", &args).unwrap();
        let (reply, answer) = oneshot::channel();
        control
            .queue_directly()
            .send(crate::mcp::control_server::ControlJob {
                request,
                reply,
                written: oneshot::channel().1,
            })
            .unwrap();
        mux.drain_control(control);
        answer
    }

    /// The submit hook of `id`'s last Enter, naming the marked `sends`, as
    /// this machine's hook comes in: after that Enter is written.
    fn submit_hook(mux: &mut Multiplexer, id: PanelId, prompt_id: &str, sends: &[SendId]) {
        mux.enters_written(id);
        let signal = crate::signal::LifecycleSignal::now(
            mux.session.id,
            id,
            crate::signal::LifecycleKind::PromptSubmit {
                prompt_id: Some(prompt_id.to_string()),
                sends: sends.to_vec(),
            },
            serde_json::Value::Null,
        )
        .proven();
        mux.ingest_signal(crate::signal::SignalEvent::Lifecycle(signal), None, None);
    }

    /// `text` sent with `watch` (absent when `None`) to an idle hooked worker,
    /// submitted and stopped, as the gate's notices and `/clear` are: whether
    /// its submit left the panel watched, and what main was handed once it
    /// stopped.
    async fn sent_and_stopped(text: &str, watch: Option<bool>) -> (bool, Vec<String>) {
        let tmp = TempDir::new().unwrap();
        let (mut mux, mut control) = mux_and_control(&tmp);
        let id = hooked_worker(&mut mux);
        let mut args = serde_json::json!({"text": text, "enter": true});
        if let Some(watch) = watch {
            args["watch"] = watch.into();
        }
        let mut answer = control_send_keys(&mut mux, &mut control, id, args);
        let marked = owed(&mux, id);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(answer.try_recv(), Ok(ControlResponse::Ok), "{text}");
        submit_hook(&mut mux, id, "p1", &marked);
        assert_eq!(state_of(&mux, id), PanelState::Working, "{text}");
        let watched = mux.worker_watched(id);
        stopped(&mut mux, id, &marked);
        let handed = mux.take_ready_round_deliveries();
        mux.shutdown();
        (watched, handed)
    }

    /// A send with `watch: false` arms no watch, whether its submit names it
    /// (a marked notice) or not (`/clear`), so nothing reaches main when its
    /// turn ends; without the option the same send arms one, as before.
    #[tokio::test]
    async fn a_send_with_watch_false_arms_no_watch_and_main_hears_nothing() {
        for text in ["[gate task=7] recorded", "/clear"] {
            let (watched, handed) = sent_and_stopped(text, Some(false)).await;
            assert!(!watched, "{text}: watch:false armed a watch");
            assert!(handed.is_empty(), "{text}: main was handed {handed:?}");

            let (watched, handed) = sent_and_stopped(text, None).await;
            assert!(watched, "{text}: the default armed no watch");
            assert_eq!(handed.len(), 1, "{text}: main was handed {handed:?}");
        }
    }

    /// A watch main armed stays through later `watch: false` sends: a
    /// submitted `/clear`, and a notice the user takes, whose withdrawal
    /// disarms only what it armed. It still hands main the panel's turn.
    #[tokio::test]
    async fn a_watch_main_armed_outlives_a_send_with_watch_false() {
        use crate::mcp::ReadPanelMode;
        let tmp = TempDir::new().unwrap();
        let (mut mux, mut control) = mux_and_control(&tmp);
        let id = hooked_worker(&mut mux);
        let mode = Some(ReadPanelMode::SinceLastTurn);
        mux.queue_tasks(id, Vec::new(), mode, None, None);
        assert!(mux.worker_watched(id));
        let unwatched =
            |text: &str| serde_json::json!({"text": text, "enter": true, "watch": false});

        let _clear = control_send_keys(&mut mux, &mut control, id, unwatched("/clear"));
        enters_due(&mut mux);
        mux.poll_pending_submits();
        submit_hook(&mut mux, id, "p1", &[]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert!(
            mux.worker_watched(id),
            "the submitted send dropped main's watch"
        );

        let _taken = control_send_keys(&mut mux, &mut control, id, unwatched("[gate task=8] note"));
        take_line(&mut mux, id);
        assert!(
            mux.worker_watched(id),
            "the taken send dropped main's watch"
        );
        assert_eq!(mux.watches[0].read_mode, ReadPanelMode::SinceLastTurn);

        stopped(&mut mux, id, &[]);
        assert_eq!(mux.take_ready_round_deliveries().len(), 1);
        mux.shutdown();
    }

    /// A panel on a turn an unwatched send opened or joined was handed that
    /// work, so main idle beside it is not stranded, a task envelope taken
    /// with the send included; one working on its own is.
    #[tokio::test]
    async fn a_turn_holding_an_unwatched_send_does_not_strand_main() {
        let tmp = TempDir::new().unwrap();
        let (mut mux, mut control) = mux_and_control(&tmp);
        let id = hooked_worker(&mut mux);
        let main = mux.main_panel_id.unwrap();
        input_up(&mut mux, main);
        let unwatched =
            serde_json::json!({"text": "[gate task=9] note", "enter": true, "watch": false});
        let _sent = control_send_keys(&mut mux, &mut control, id, unwatched);
        let sent = owed(&mux, id);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        submit_hook(&mut mux, id, "p1", &sent);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert!(!mux.worker_watched(id));
        mux.poll_stranded_main();
        assert!(
            mux.main_stranded_last_nudge.is_none(),
            "an unwatched send strands main"
        );
        stopped(&mut mux, id, &sent);
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        let task = entered(&mut mux, id, "[task 1] do it", Submission::TaskEnvelope);
        let note = entered(&mut mux, id, "[gate task=9] note", Submission::Unwatched);
        mux.panels.iter_mut().find(|p| p.id == id).unwrap().state = PanelState::Idle;
        submitted(&mut mux, id, "p2", &[task, note]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        mux.poll_stranded_main();
        assert!(
            mux.main_stranded_last_nudge.is_none(),
            "a task taken with it strands main"
        );

        let loose = agent_panel(&mut mux);
        mux.panels.iter_mut().find(|p| p.id == loose).unwrap().state = PanelState::Working;
        mux.poll_stranded_main();
        assert!(
            mux.main_stranded_last_nudge.is_some(),
            "the loose panel strands main"
        );
        mux.shutdown();
    }

    /// A `watch: false` send whose line fires no hook (`/model`) is not the
    /// send of a line after it: the user's own prompt after it is watched.
    #[tokio::test]
    async fn a_line_after_an_unwatched_send_that_fired_no_hook_is_watched() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let tmp = TempDir::new().unwrap();
        let (mut mux, mut control) = mux_and_control(&tmp);
        let id = hooked_worker(&mut mux);
        let model = serde_json::json!({"text": "/model", "enter": true, "watch": false});
        let mut answer = control_send_keys(&mut mux, &mut control, id, model);
        enters_due(&mut mux);
        mux.poll_pending_submits();
        assert_eq!(answer.try_recv(), Ok(ControlResponse::Ok));
        assert_eq!(state_of(&mux, id), PanelState::Idle);

        user_types(&mut mux, id);
        mux.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        submit_hook(&mut mux, id, "p1", &[]);
        assert_eq!(state_of(&mux, id), PanelState::Working);
        assert!(mux.worker_watched(id), "the user's prompt opened unwatched");
        mux.shutdown();
    }
}
