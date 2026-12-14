//! Multiplexer runtime — the live object behind `caucus run_tui`.
//!
//! Ties the leaf modules into a running session: it owns the panel vector,
//! the [`crate::render::Layout`], the [`crate::input::FocusRouter`], the
//! turn-signal [`SignalServer`], and the worktree [`CleanupQueue`].
//!
//! Single-owner discipline (`docs/design.md` §9.1):
//! * panels are created/destroyed only through [`Multiplexer::spawn_panel`] /
//!   [`Multiplexer::kill_panel`], which delegate to `panel::lifecycle`;
//! * manifests are written only through `agent::manifest::write`;
//! * worktree removal is enqueued only through `worktree::cleanup`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result};

use crate::a2a::store::TaskStore;
use crate::agent::manifest::AgentManifest;
use crate::config::Config;
use crate::input::FocusRouter;
use crate::mcp::control_server::ControlServer;
use crate::mcp::events::EventFeed;
use crate::panel::lifecycle::Panel;
use crate::render::{Layout, LayoutMode, LayoutTree, Rect};
use crate::session::id::{PanelId, SessionId};
use crate::session::lock::{SessionLock, SessionLockError};
use crate::session::state::Session;
use crate::signal::server::SignalServer;
use crate::worktree::cleanup::CleanupQueue;

mod control;
mod host_restore;
mod hosts;
mod input;
mod lane;
mod layout;
mod mcp;
mod persist;
mod rounds;
mod scroll;
mod sends;
mod spawn;
mod spawn_async;
mod tasks;
mod unbound;
mod visible;
mod wait;

use self::lane::{InputId, Lane};
use self::mcp::Reply;
use self::rounds::{MainNotice, WorkerWatch};
pub(crate) use self::scroll::ScrollState;

/// The live multiplexer: one [`Session`] plus every panel running in it.
pub struct Multiplexer {
    /// The session this multiplexer drives.
    pub session: Session,
    /// Merged role configuration (embedded + global + project).
    pub config: Config,
    /// Single-instance lock on the session root, held for this multiplexer's
    /// lifetime so no second caucus can open the same session concurrently. Kept
    /// only for its `Drop` (the kernel releases the lock on process exit).
    _session_lock: SessionLock,
    /// Live panels, in spawn order — also the focus-cycle order.
    panels: Vec<Panel>,
    /// Per-panel agent manifest, keyed by panel id. Mutated only via
    /// `agent::manifest::write`.
    manifests: HashMap<PanelId, AgentManifest>,
    /// Current screen layout — the projection of [`Multiplexer::layout_tree`]
    /// onto [`Multiplexer::area`] (or a single full-area slot while zoomed),
    /// recomputed on every spawn/kill/resize/move.
    layout: Layout,
    /// The live binary space-partition behind the tiling. Rebuilt from the
    /// `layout_mode` preset + panel order on every structural change — spawn,
    /// kill ([`Multiplexer::rebuild_layout_tree`]) — and projected onto the
    /// screen area by [`Multiplexer::reflow`], which also re-projects the same
    /// tree on a plain terminal resize. `None` until the first panel is
    /// spawned.
    layout_tree: Option<LayoutTree>,
    /// Input focus + reserved-prefix state.
    focus: FocusRouter,
    /// Worktree cleanup queue (serial, off the UI path).
    cleanup: CleanupQueue,
    /// Turn-signal socket path injected into spawned agents as `CAUCUS_SOCK`.
    sock_path: PathBuf,
    /// Control socket path — the main worker panel's MCP server connects here
    /// (`docs/design.md` §0 #4). Wired into the main worker panel's `.mcp.json`.
    control_sock_path: PathBuf,
    /// Whole-screen area the layout tiles.
    area: Rect,
    /// Set when the user requested quit (`Ctrl-A q`).
    quit: bool,
    /// Monotonic counter for agent-name suffixes per role.
    role_counts: HashMap<String, usize>,
    /// One watch per worker caucus owes the main worker a result for
    /// ([`Multiplexer::poll_worker_watches`]). Armed when caucus hands a
    /// sub-panel a prompt, dropped when its result is delivered.
    watches: Vec<WorkerWatch>,
    /// Panels a watch still owes main while that watch is *moved out* of
    /// `watches` — each delivery path takes the list so its per-watch poll can
    /// borrow `self` mutably.
    ///
    /// Without this, "is this panel already watched"
    /// ([`Multiplexer::worker_watched`]) would read `false` for every panel
    /// mid-poll, and the backlog feed — which re-prompts a panel from *inside*
    /// the poll, through `send_keys` → `note_prompt_delivered` →
    /// [`Multiplexer::arm_worker_watch`] — would arm a second watch on a panel
    /// that already has one, delivering it to main twice. Holding the owed
    /// panels here keeps that predicate true wherever the watch currently
    /// lives.
    watched_in_flight: HashSet<PanelId>,
    /// `spawn_role(worktree=true)` calls whose `git worktree add` is running on
    /// a worker thread. Finished off the event loop so a slow worktree create
    /// never freezes the TUI; completed by [`Multiplexer::poll_pending_spawns`].
    pending_spawns: Vec<spawn_async::PendingSpawn>,
    /// `wait` calls whose panel was still busy when drained; answered by
    /// [`Multiplexer::poll_waits`].
    pending_waits: Vec<wait::PendingWait>,
    /// Each panel's input lane ([`lane::step`]): what it is owed and what its
    /// input line holds. Every write to a panel's PTY goes through it.
    lanes: HashMap<PanelId, Lane>,
    /// Who waits for the answer of each accepted input not yet answered.
    replies: HashMap<InputId, Reply>,
    /// The last [`InputId`] given out.
    next_input: InputId,
    /// The panel awaiting a close confirmation (`Ctrl-A x`), or `None`. While
    /// `Some`, the close-confirm prompt is drawn and the focus router captures
    /// keys ([`crate::input::FocusRouter::set_confirm_open`]): `y` kills the
    /// panel via [`Multiplexer::kill_panel`], `n`/`Esc` clears it. The main
    /// worker panel is never placed here — it is protected from closing.
    pending_close: Option<PanelId>,
    /// The main worker panel — the round-delivery target. Set when the main
    /// panel is spawned; `None` before then.
    main_panel_id: Option<PanelId>,
    /// Instant of the last *un-submitted* human keystroke to the main panel —
    /// i.e. the user may be mid-composing a line that has not been sent yet.
    /// Cleared the moment that line is submitted
    /// ([`Multiplexer::open_turn`]), so it never outlives the
    /// compose and a stale timestamp from an already-submitted line cannot hold
    /// the next round. Gates round delivery: caucus holds an injected turn for
    /// `COMPOSE_GRACE` after this instant so the injection never lands in the
    /// middle of a line the user is composing.
    main_compose_since: Option<Instant>,
    /// True when caucus continued the main worker's *previous* turn boundary by
    /// answering its Stop hook with a due round (`Deliver`) instead of letting
    /// the turn stop. The alternation gate of
    /// [`Multiplexer::handle_signal_with_reply`]: caucus must not hook-continue
    /// the main on two consecutive boundaries, so after one continuation the
    /// next Stop is *allowed* — the main reaches a real `Idle` boundary, where
    /// Claude Code can compact and the user can type, and any still-due round
    /// rides the `main_deliverable`-gated keystroke push
    /// ([`Multiplexer::poll_worker_watches`]) instead. Without the bound a
    /// stream of due rounds answers `Deliver` every turn and the main never
    /// returns to idle — it wedges in a continue→compact→continue loop. Set on
    /// every main Stop to whether *this* boundary was hook-continued, so an
    /// allowed boundary clears it and the next continuation is free again.
    main_last_boundary_hook_continued: bool,
    /// Blocking prompts already announced to the main worker, keyed by the
    /// panel showing one — value is the prompt's content signature
    /// ([`rounds::BlockedPrompt::signature`]). Dedups the proactive
    /// blocked-panel push ([`Multiplexer::poll_round_blocked_panels`]) so a
    /// panel sitting on one selection menu or `[y/n]` prompt is announced once,
    /// not every tick; an entry is dropped when its panel leaves the prompt, and
    /// replaced when the prompt's content changes.
    notified_blockers: HashMap<PanelId, u64>,
    /// Round-panel selection menus caucus has already auto-answered on the main
    /// worker's behalf, keyed by the panel — value is the answered menu's
    /// content signature ([`rounds::BlockedPrompt::signature`]). Dedups the
    /// auto-answer in [`Multiplexer::poll_round_blocked_panels`] so a menu that
    /// is still on screen the tick after it was answered (before the agent
    /// redraws) is not re-driven; the entry is dropped when the panel leaves the
    /// prompt, so a later menu is resolved afresh. Distinct from
    /// `notified_blockers`: that tracks prompts handed *to* the main worker,
    /// this tracks prompts caucus answered *for* it under its pre-authorized
    /// [`crate::mcp::protocol::SelectionPolicy`].
    auto_answered: HashMap<PanelId, u64>,
    /// Panels on which caucus submitted a *local* slash command (`/compact`,
    /// `/clear`) and, having classified it, deliberately opened **no** capture
    /// turn for it: set by the Enter that submits it ([`lane::Note::Submit`]'s
    /// `local`). Consumed by [`Multiplexer::close_local_command`] when the
    /// command's lifecycle hook fires: with the marker set there is no turn of
    /// caucus's to close, so the close must touch neither the capture turn nor
    /// the panel state. Each carries the screen evidence that ends it without
    /// its hook ([`Multiplexer::poll_lost_turns`]): the panel back on its idle
    /// prompt.
    ///
    /// This is the identity `close_local_command` otherwise lacks. Without it
    /// the close decides from the *live* state and so cannot tell "the turn I
    /// opened" from "a prompt that arrived while the command was still
    /// running" — the second case ends a turn the command never started, flips
    /// the panel to `Idle`, and lets its watch settle on the *previous* turn's
    /// output (Invariant I-9's latch, taken from work the new prompt never
    /// did). A panel *not* in this set typed the command by hand: keystrokes
    /// arrive byte-by-byte and cannot be classified, so a turn *was* opened for
    /// it and the hook is the only thing that can close it.
    local_commands_without_turn: HashMap<PanelId, input::LostTurnProbe>,
    /// Prompts caucus delivered to a panel whose own turn has not closed yet.
    ///
    /// A prompt submitted while the panel's turn is already open does not start
    /// a turn: the agent CLI queues it and runs it after the current one. caucus
    /// would otherwise have no record of it at all — `begin_turn` no-ops on an
    /// open turn and `arm_worker_watch` no-ops on a watched panel — so the
    /// *earlier* turn's Stop looked like the queued prompt's boundary: the panel
    /// went `Idle`, its watch latched (Invariant I-9), and main was handed the
    /// earlier turn's output as the queued prompt's answer while the queued
    /// prompt had not run. Delivery then spent the watch, so the queued prompt's
    /// real result was never reported at all.
    ///
    /// Symmetric accounting through one owner each: incremented only by
    /// the write of a `\r` that submits a prompt ([`lane::Note::Submit`], in
    /// `apply_write`) and its hook-reply sibling; decremented only by
    /// [`Multiplexer::consume_outstanding_prompt`] at a real turn boundary. A
    /// non-zero remainder means the panel is *between* queued prompts, not
    /// between turns — the boundary re-opens a capture turn and keeps the panel
    /// `Working`, so the watch cannot latch until the last queued prompt ends.
    ///
    /// Kept only for panels not in `submit_hooked`.
    outstanding_prompts: HashMap<PanelId, u32>,
    /// Panels whose own claude's `UserPromptSubmit` hook has reached caucus.
    /// Its hooks report every turn of theirs: a submit opens one caucus did
    /// not, and a Stop ends it unless a send of `sends` it submitted is
    /// still to run, so their `\r`s count nothing. Every other panel (codex, a
    /// claude whose hooks predate the submit hook or lost the panel's env)
    /// counts its `\r`s.
    submit_hooked: HashSet<PanelId>,
    /// The `prompt_id` a submit-hooked panel's submits last carried.
    hooked_turns: HashMap<PanelId, String>,
    /// The marked sends caucus pasted to claude panels that no Stop has
    /// reported claude took. While one submitted is left on a submit-hooked
    /// panel, the panel is working: claude runs it as a turn to come.
    sends: sends::SendBook,
    /// Per-panel evidence for lost-turn reconciliation
    /// ([`Multiplexer::poll_lost_turns`], [`input::LostTurnProbe`]). Only
    /// panels currently `Working` carry an entry; it is dropped when the panel
    /// leaves `Working` (a real boundary), sits on a blocked prompt, or is
    /// detached.
    lost_turn_probe: HashMap<PanelId, input::LostTurnProbe>,
    /// Notices waiting to be announced to the main worker: `question` notes
    /// posted by panel agents (`caucus signal note --kind question`), and
    /// `broadcast` sends that failed after the broadcast was answered. FIFO,
    /// drained
    /// one per tick by [`Multiplexer::poll_main_notices`] under the same
    /// `main_deliverable` gate as every other caucus→main push. Capped at
    /// [`rounds::MAIN_NOTICE_CAP`] (oldest dropped, with a warning) so a
    /// runaway agent cannot grow it unbounded. Ephemeral, like
    /// `watches`: a notice does not survive a caucus restart.
    pending_main_notices: VecDeque<MainNotice>,
    /// Instant of the last stranded-main nudge, or `None` while not stranded.
    /// caucus's only caucus→main pushes require a registered round; if the
    /// main worker ends its turn without one while sub-panels still run, no
    /// path ever re-prompts it. [`Multiplexer::poll_stranded_main`] prods it,
    /// rate-limited by this latch (`STRANDED_NUDGE_COOLDOWN`) so a main that
    /// keeps idling without registering a round is nudged periodically, never
    /// every tick. Cleared the moment main is no longer stranded, so a fresh
    /// stranding re-arms immediately.
    main_stranded_last_nudge: Option<Instant>,
    /// Panel arrangement mode for [`Layout::reflow`]. Fixed for a session:
    /// selected by `[settings] layout` on a fresh start, or restored from the
    /// persisted record on `caucus resume` ([`Multiplexer::set_layout_mode`]).
    layout_mode: LayoutMode,
    /// When `Some` and the id is still live, the layout shows only that panel
    /// full-screen (`Ctrl-A z`). Hidden panels keep running — `pump_all`
    /// always pumps every panel; only the layout is restricted.
    zoom: Option<PanelId>,
    /// When set, the read-only transcript overlay is drawn on top of the
    /// panels (`Ctrl-A t`). Draw-time only — panels keep pumping and input
    /// keeps routing as normal.
    show_transcript: bool,
    /// Open scrollback pager (`Ctrl-A [`), or `None` for the live tiled view.
    /// While `Some`, the pager is drawn full-screen and captures input via the
    /// router's `scroll_open` gate; panels keep pumping underneath.
    scroll: Option<ScrollState>,
    /// Git branch of each worktree-backed panel, keyed by panel id. The
    /// manifest stores only the worktree *path* (which is removed on
    /// shutdown); the branch persists and is what `caucus resume` re-attaches
    /// a worktree on. Populated at spawn, dropped on kill.
    worktree_branches: HashMap<PanelId, String>,
    /// Cached screen scan per panel, keyed by panel id, valued by the grid
    /// `generation` it was computed against plus the [`rounds::ScreenScan`]
    /// (blocked prompt and turn activity).
    /// [`Multiplexer::poll_round_blocked_panels`] and
    /// [`Multiplexer::poll_lost_turns`] run every tick; without this they
    /// would re-materialise each panel's full viewport and re-run the grid
    /// scanners on every iteration even when the grid did not change. The
    /// cache recomputes only when a panel's grid generation advances; an entry
    /// is pruned when its panel is killed.
    screen_scan_cache: HashMap<PanelId, (u64, rounds::ScreenScan)>,
    /// The branch tip each panel's lane was last checked against for superseded
    /// commits ([`Multiplexer::record_commit_supersessions`]). A commit's
    /// reachability from a branch can only change when the branch ref moves, so
    /// an unchanged tip means no recorded commit left the lane and the
    /// per-commit `merge-base` calls can be skipped entirely: one `rev-parse`
    /// (~2ms) answers for the whole lane, instead of one process per commit on
    /// every turn signal. Absent means "never checked" — the next turn checks
    /// everything. An entry is pruned when its panel is killed.
    checked_branch_tips: HashMap<PanelId, String>,
    /// Notice to inject into the resumed main worker once it is idle: the
    /// in-flight rounds a prior caucus instance dropped on quit/crash. The
    /// main worker's claude conversation reloads still believing its
    /// `register_round` is live, so without this it waits forever for a
    /// delivery that can never come. Set once by
    /// [`Multiplexer::ingest_resumed_rounds`] from the persisted
    /// `pending-rounds.json`; delivered and cleared by
    /// [`Multiplexer::poll_resume_notice`]. `None` on a fresh launch.
    resume_round_notice: Option<String>,
    /// Instant of the last child-liveness probe, or `None` before the first.
    /// [`Multiplexer::pump_all`] drains every PTY each tick for responsiveness
    /// but probes process liveness (a `try_wait`/`waitpid` syscall per panel)
    /// only every `LIVENESS_PROBE_INTERVAL`: on the idle loop (~250 Hz) a
    /// per-panel `waitpid` every tick is pure overhead, and a child exit may
    /// surface up to one interval late without any user-visible cost.
    last_liveness_probe: Option<Instant>,
    /// Monotonic counter bumped on every handled key event and on every
    /// [`Multiplexer::resize`]. The draw loop is dirty-gated on
    /// [`Multiplexer::render_signature`], whose other inputs (grid
    /// generations, panel set, derived states) cover everything that changes
    /// off a PTY read or a turn signal. View changes with no such counter —
    /// layout/zoom/scroll/transcript toggles, the prefix-armed status hint,
    /// the close-confirm prompt, a terminal-resize reflow — go through this
    /// epoch, the catch-all that forces exactly one redraw.
    view_epoch: u64,
    /// An OSC 52 set-clipboard escape sequence the pager's copy-mode yank
    /// queued, awaiting flush to the host terminal. The Multiplexer never
    /// writes to stdout itself (it owns no terminal handle and must stay
    /// unit-testable); the event loop drains this with
    /// [`Multiplexer::take_pending_clipboard`] and writes it. `None` when no
    /// copy is pending.
    pending_clipboard: Option<String>,
    /// Claude conversation ids whose unbound signals this session has already
    /// judged not-ours after a *complete* lineage read
    /// ([`Multiplexer::resolve_unbound_panel`]). Every ordinary Claude Code
    /// session on the machine broadcasts unbound signals when its env is
    /// missing and a caucus socket exists, so without this cache each of its
    /// turns would re-read its transcript head. A conversation that was not
    /// ours cannot become ours later — panels caucus spawns are matched by the
    /// exact-id rule before this cache is consulted.
    unbound_unclaimed: HashSet<String>,
    /// The `subscribe_events` feed: the `list_panels` rows last published and
    /// their `seq` ([`Multiplexer::publish_panel_events`]).
    events: EventFeed,
    /// Every A2A task of the session — their single owner and writer
    /// (Invariant I-11). Changed only through [`Multiplexer::apply_task_delta`]'s
    /// callers, which hand it each [`crate::a2a::store::Delta`].
    tasks: TaskStore,
    /// Blocking `SendMessage` calls waiting for their task to settle,
    /// answered by [`Multiplexer::apply_task_delta`].
    parked_sends: Vec<tasks::ParkedSend>,
    /// Task envelopes owed and in flight ([`Multiplexer::poll_task_delivery`]).
    outbox: tasks::TaskOutbox,
    /// Links to the `hosts.toml` sub-hosts ([`Multiplexer::connect_hosts`]).
    hosts: hosts::Hosts,
}

/// Whether [`Multiplexer::new`] is opening a brand-new session or reopening a
/// persisted one (`caucus resume`). The two intents differ at exactly one
/// point — whether the session root directory may be *created*:
///
/// * `Fresh` allocates a new session, so it creates `<root>/`.
/// * `Resume` reopens an existing one. It must NOT create `<root>/`: a missing
///   root means the state was pruned by `caucus gc` (concurrently, or earlier),
///   and recreating it would resurrect an empty session and silently proceed
///   on lost pending-rounds / manifests / capture logs. Resume requires the
///   root to already exist and fails cleanly otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    /// A new session — create the session root.
    Fresh,
    /// A resumed session — the root must already exist; never recreate it.
    Resume,
}

impl Multiplexer {
    /// Build a multiplexer for `session`, binding the turn-signal socket and
    /// the MCP control socket (`docs/design.md` §0 #4).
    ///
    /// The lock is acquired *before* any directory is created so a resume can
    /// never recreate (resurrect) a session root that `caucus gc` is pruning:
    /// `gc` holds the same lock across its `remove_dir_all`, so either we win
    /// the lock and it skips this session (raced), or it wins and our acquire
    /// fails. `mode` decides whether the root may be created at all (see
    /// [`LaunchMode`]). The `agents/` + `panels/` subdirectories are then
    /// created under the held lock so manifest writes and capture spills have a
    /// home.
    ///
    /// Returns the multiplexer plus the two socket servers the event loop
    /// drains: the [`SignalServer`] (turn signals) and the [`ControlServer`]
    /// (main worker MCP tool calls).
    pub fn new(
        session: Session,
        config: Config,
        area: Rect,
        prefix: char,
        mode: LaunchMode,
    ) -> Result<(Self, SignalServer, ControlServer)> {
        // The session root: `Fresh` creates it; `Resume` requires it to already
        // exist and must never recreate it (that would resurrect a gc-pruned
        // session — see `LaunchMode::Resume`).
        match mode {
            LaunchMode::Fresh => {
                std::fs::create_dir_all(&session.root_dir)
                    .with_context(|| format!("create {}", session.root_dir.display()))?;
            }
            LaunchMode::Resume if !session.root_dir.is_dir() => {
                anyhow::bail!(
                    "session {} state directory is gone ({}) — it was pruned by \
                     `caucus gc`; there is nothing left to resume",
                    session.id,
                    session.root_dir.display(),
                );
            }
            LaunchMode::Resume => {}
        }

        // Claim the session before creating subdirs or binding its sockets:
        // `SignalServer::bind` unlinks any existing socket, so acquiring the
        // lock first means a second caucus refuses here instead of stealing the
        // live owner's socket. Acquiring before the subdir `create_dir_all`
        // also keeps a racing `gc` from resurrecting the tree underneath us: the
        // lock file lives inside `<root>`, so if `gc` already removed the root
        // this acquire fails (its open hits `NotFound`) rather than rebuilding
        // it. The lock is held for the multiplexer's lifetime.
        let session_lock = SessionLock::acquire(&session.root_dir).map_err(|err| match err {
            SessionLockError::AlreadyRunning { .. } => anyhow::anyhow!(
                "session {} is already open in another caucus process; \
                 close it first (or it exited uncleanly — retry)",
                session.id
            ),
            other => anyhow::Error::new(other),
        })?;

        std::fs::create_dir_all(session.root_dir.join("agents"))
            .with_context(|| format!("create {}", session.root_dir.display()))?;
        std::fs::create_dir_all(session.root_dir.join("panels"))?;
        let tasks = TaskStore::open(&session.root_dir)
            .with_context(|| format!("open the task store under {}", session.root_dir.display()))?;

        let sock_path = socket_path(&session);
        let signal_server = SignalServer::bind(&sock_path)
            .with_context(|| format!("bind turn-signal socket {}", sock_path.display()))?;

        let events = EventFeed::new();
        let control_sock_path = session.control_sock_path();
        let control_server =
            ControlServer::bind(&control_sock_path, events.subscriber(), session.id)
                .with_context(|| format!("bind control socket {}", control_sock_path.display()))?;

        let (cleanup, _consumer) = CleanupQueue::spawn();

        // The fixed arrangement a fresh session tiles into. Runtime cycling was
        // removed, so `[settings] layout` is the sole selector; a resumed
        // session overrides this with its persisted mode (`caucus resume` calls
        // `set_layout_mode`). Read before the struct literal moves `config`.
        let layout_mode = config.settings.layout;

        Ok((
            Self {
                session,
                config,
                _session_lock: session_lock,
                panels: Vec::new(),
                manifests: HashMap::new(),
                layout: Layout::default(),
                layout_tree: None,
                focus: FocusRouter::with_prefix(prefix),
                cleanup,
                sock_path,
                control_sock_path,
                area,
                quit: false,
                role_counts: HashMap::new(),
                watches: Vec::new(),
                watched_in_flight: HashSet::new(),
                pending_spawns: Vec::new(),
                pending_waits: Vec::new(),
                lanes: HashMap::new(),
                replies: HashMap::new(),
                next_input: 0,
                pending_close: None,
                main_panel_id: None,
                main_compose_since: None,
                main_last_boundary_hook_continued: false,
                notified_blockers: HashMap::new(),
                pending_main_notices: VecDeque::new(),
                auto_answered: HashMap::new(),
                local_commands_without_turn: HashMap::new(),
                outstanding_prompts: HashMap::new(),
                submit_hooked: HashSet::new(),
                hooked_turns: HashMap::new(),
                sends: sends::SendBook::default(),
                lost_turn_probe: HashMap::new(),
                main_stranded_last_nudge: None,
                layout_mode,
                zoom: None,
                show_transcript: false,
                scroll: None,
                worktree_branches: HashMap::new(),
                screen_scan_cache: HashMap::new(),
                checked_branch_tips: HashMap::new(),
                resume_round_notice: None,
                last_liveness_probe: None,
                view_epoch: 0,
                pending_clipboard: None,
                unbound_unclaimed: HashSet::new(),
                events,
                tasks,
                parked_sends: Vec::new(),
                outbox: tasks::TaskOutbox::new(),
                hosts: hosts::Hosts::new(),
            },
            signal_server,
            control_server,
        ))
    }

    /// The MCP control socket path — wired into the main worker panel's `.mcp.json`.
    pub fn control_sock_path(&self) -> &std::path::Path {
        &self.control_sock_path
    }

    /// Live panels, in focus-cycle order.
    pub fn panels(&self) -> &[Panel] {
        &self.panels
    }

    /// The current layout.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The whole-screen area the layout currently tiles — the basis of
    /// [`Multiplexer::layout`]. The event loop compares this against the
    /// terminal's actual size each tick to heal a Resize event lost during a
    /// display wake (see `tui::event_loop`).
    pub fn area(&self) -> Rect {
        self.area
    }

    /// The reserved prefix letter — caucus commands are `Ctrl-<this>`.
    pub fn prefix(&self) -> char {
        self.focus.prefix()
    }

    /// The focused panel id, if any.
    pub fn focused(&self) -> Option<PanelId> {
        self.focus.focused()
    }

    /// Whether a quit was requested.
    pub fn should_quit(&self) -> bool {
        self.quit
    }

    /// The turn-signal socket path.
    pub fn sock_path(&self) -> &std::path::Path {
        &self.sock_path
    }

    /// Per-panel manifests, keyed by panel id — read-only, for the overlay.
    pub fn manifests(&self) -> &HashMap<PanelId, AgentManifest> {
        &self.manifests
    }

    /// Whether the read-only transcript overlay is currently shown.
    pub fn show_transcript(&self) -> bool {
        self.show_transcript
    }

    /// The panel awaiting a close confirmation (`Ctrl-A x`), if the prompt is
    /// open — drives the confirm prompt drawn in the status bar.
    pub fn pending_close(&self) -> Option<PanelId> {
        self.pending_close
    }

    /// A hash of everything `tui::draw` reads, so the event loop can
    /// skip a redraw when nothing visible changed (the idle-CPU floor: an idle
    /// session otherwise repaints the whole screen every 16 ms `TICK`).
    ///
    /// The inputs partition cleanly by what can change them:
    /// - **PTY reads** bump each panel's grid `generation` (any byte ingest,
    ///   including cursor moves — see `Grid::advance`). Only panels holding a
    ///   layout slot contribute it: `draw` paints no other grid, so output
    ///   behind a zoom repaints nothing.
    /// - **Spawn/kill** change the panel set (ids + count).
    /// - **Turn signals / exit reaping** change `state_label`, the
    ///   manifest-derived state, and the lane-event count (the transcript
    ///   overlay's turn count and last message change only with an appended
    ///   event).
    /// - **Keystrokes and terminal resizes** change the view with no other
    ///   counter, so they bump `view_epoch` (focus, layout, zoom, scroll,
    ///   transcript, prefix hint, close-confirm, resize reflow).
    ///
    /// Per-panel and per-manifest contributions are XOR-folded so the
    /// non-deterministic `HashMap` iteration order of `manifests` cannot
    /// perturb the result. The draw loop also forces a periodic redraw, so a
    /// missed input degrades to bounded staleness, never a permanent freeze.
    pub fn render_signature(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        fn hash_one(v: impl Hash) -> u64 {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            v.hash(&mut h);
            h.finish()
        }
        let mut acc = hash_one((self.view_epoch, self.focused(), self.panels.len()));
        for p in &self.panels {
            let generation = self.layout.rect_of(p.id).map(|_| p.grid().generation());
            acc ^= hash_one((p.id, generation, p.state_label(), p.role.as_str()));
        }
        for (id, manifest) in &self.manifests {
            acc ^= hash_one((
                *id,
                manifest.derived_state().as_str(),
                manifest.lane_events().len(),
            ));
        }
        acc
    }
}

/// Choose a turn-signal socket path for `session`.
///
/// `docs/design.md` §7.1 names `<repo>/.caucus/sessions/<id>/caucus.sock`, but
/// a unix-domain socket path has a hard OS length cap (`SUN_LEN`, ~104 bytes
/// on macOS). A deep repo path easily blows that, so the socket is bound in
/// the system temp dir under a short, session-keyed name instead. The path is
/// injected into every agent as `CAUCUS_SOCK`, so its exact location is an
/// internal detail — only the env var is contract.
fn socket_path(session: &Session) -> PathBuf {
    std::env::temp_dir().join(format!("caucus-{}.sock", session_suffix(session.id)))
}

/// The default control socket path of session `id` — distinct from the
/// turn-signal socket, same SUN_LEN-safe temp-dir scheme. `caucus ctl
/// --session` derives it the same way, so it cannot find a `caucus --sock`.
pub fn control_socket_path(id: SessionId) -> PathBuf {
    std::env::temp_dir().join(format!("caucus-{}-ctl.sock", session_suffix(id)))
}

/// Short, collision-safe session suffix (last 10 ULID chars) — keeps socket
/// paths well under the OS `SUN_LEN` cap.
fn session_suffix(id: SessionId) -> String {
    let id = id.to_string();
    id.chars()
        .rev()
        .take(10)
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

#[cfg(test)]
pub(crate) mod test_support;

/// Per-pass loop-turn cost against panel count (`#[ignore]`d profile).
#[cfg(test)]
mod tick_profile;

/// Loop stall from a control-socket burst (`#[ignore]`d profile).
#[cfg(test)]
mod control_profile;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::runtime::test_support::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn new_creates_session_dirs_and_socket() {
        let tmp = TempDir::new().unwrap();
        let session = Session::new("test", tmp.path().to_path_buf());
        let config = Config::load(tmp.path()).unwrap();
        // Hold the signal server handle: the turn-signal socket exists only
        // while it is alive (removed on drop — see `SignalServer`'s Drop).
        let (mux, _signal, _control) =
            Multiplexer::new(session, config, area(), 'a', LaunchMode::Fresh).unwrap();
        assert!(mux.session.root_dir.join("agents").is_dir());
        assert!(mux.session.root_dir.join("panels").is_dir());
        assert!(mux.sock_path().exists());
    }

    #[tokio::test]
    async fn new_binds_a_control_socket() {
        let tmp = TempDir::new().unwrap();
        let session = Session::new("test", tmp.path().to_path_buf());
        let config = Config::load(tmp.path()).unwrap();
        let (mux, _signal, control) =
            Multiplexer::new(session, config, area(), 'a', LaunchMode::Fresh).unwrap();
        // The control socket is distinct from the turn-signal socket and
        // exists on disk.
        assert!(control.sock_path().exists());
        assert_ne!(control.sock_path(), mux.sock_path());
        assert_eq!(mux.control_sock_path(), control.sock_path());
    }

    /// A session given a control socket path (`caucus --sock`) binds there,
    /// and that is the path main's MCP config and the agent card name.
    #[tokio::test]
    async fn new_binds_the_control_socket_the_session_names() {
        let tmp = TempDir::new().unwrap();
        let mut session = Session::new("test", tmp.path().to_path_buf());
        let sock = tmp.path().join("gate-ctl.sock");
        session.control_sock = Some(sock.clone());
        let config = Config::load(tmp.path()).unwrap();
        let (mux, _signal, control) =
            Multiplexer::new(session, config, area(), 'a', LaunchMode::Fresh).unwrap();
        assert_eq!(control.sock_path(), sock);
        assert_eq!(mux.control_sock_path(), sock);
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
        assert_eq!(mux.build_record().control_sock, Some(sock));
    }

    /// `Resume` must never recreate a session root: a missing directory means
    /// the state was pruned by `caucus gc`, so resuming would resurrect an
    /// empty session and silently proceed on lost pending-rounds / manifests.
    /// It fails cleanly and leaves the directory absent (no resurrection).
    #[tokio::test]
    async fn resume_on_a_pruned_root_fails_without_resurrecting() {
        let tmp = TempDir::new().unwrap();
        let session = Session::new("test", tmp.path().to_path_buf());
        let root = session.root_dir.clone();
        let config = Config::load(tmp.path()).unwrap();
        // The session was never created (stand-in for a gc-pruned root).
        assert!(!root.exists());

        let err = match Multiplexer::new(session, config, area(), 'a', LaunchMode::Resume) {
            Ok(_) => panic!("resuming a pruned session must fail"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("pruned by `caucus gc`"),
            "the error must name the gc prune, got: {err}"
        );
        assert!(
            !root.exists(),
            "a failed resume must not resurrect the session directory"
        );
    }

    /// A session has one main while it is open, new or resumed: a second
    /// would link the same session to its sub-hosts, whose welcome has a link
    /// kill the panels its main does not hold.
    #[tokio::test]
    async fn a_second_main_cannot_open_a_live_session() {
        let tmp = TempDir::new().unwrap();
        let session = Session::new("test", tmp.path().to_path_buf());
        let config = Config::load(tmp.path()).unwrap();
        let _first = Multiplexer::new(
            session.clone(),
            config.clone(),
            area(),
            'a',
            LaunchMode::Fresh,
        )
        .unwrap();
        let err = match Multiplexer::new(session, config, area(), 'a', LaunchMode::Resume) {
            Ok(_) => panic!("a second main opened a live session"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("already open"), "{err}");
    }

    /// `Resume` on an existing root opens it in place (the normal resume path),
    /// creating the `agents/` + `panels/` subdirs under the held lock.
    #[tokio::test]
    async fn resume_on_an_existing_root_opens_in_place() {
        let tmp = TempDir::new().unwrap();
        let session = Session::new("test", tmp.path().to_path_buf());
        let root = session.root_dir.clone();
        let config = Config::load(tmp.path()).unwrap();
        // Stand in for a persisted session whose root already exists.
        std::fs::create_dir_all(&root).unwrap();

        let (mux, _signal, _control) =
            Multiplexer::new(session, config, area(), 'a', LaunchMode::Resume).unwrap();
        assert!(mux.session.root_dir.join("agents").is_dir());
        assert!(mux.session.root_dir.join("panels").is_dir());
    }
}
