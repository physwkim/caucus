//! The task store — the single owner and writer of task state
//! (`docs/design.md` §13, Invariant I-11).
//!
//! Every task lives in `<session_root>/tasks/<id>.json`. A mutation builds the
//! task's next value, writes it, and only then replaces the one in memory, so
//! a failed write leaves the task exactly as it was and the caller is told.
//! Each mutation returns a [`Delta`]: what changed, as A2A stream items, for
//! the multiplexer to publish and deliver.
//!
//! A task is an `Entry`: `Open` or `Closed`. Only an open task has methods
//! that change it, and closing one consumes it into a `ClosedTask`, which
//! has none — a terminal task cannot change by construction, not by a check
//! someone has to remember. What an assignee may report is a [`Report`],
//! which cannot say `submitted` or `canceled`: a task is submitted only by
//! [`TaskStore::create`] and canceled only by [`TaskStore::cancel`].

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use tracing::warn;
use uuid::Uuid;

use super::model::{
    Artifact, ListTasksRequest, Message, Part, PartContent, Role, StreamResponse, Task,
    TaskArtifactUpdateEvent, TaskState, TaskStatus, TaskStatusUpdateEvent,
};
use crate::session::id::PanelId;

/// Directory under the session root that holds the task files.
pub const TASKS_DIR: &str = "tasks";

/// `ListTasks` page size when the request names none, and the largest
/// accepted (§3.1.4 / `ListTasksRequest.page_size`).
pub const DEFAULT_PAGE_SIZE: i32 = 50;
pub const MAX_PAGE_SIZE: i32 = 100;

/// A task id: a UUID v4 from the OS random source, so it cannot be guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(Uuid);

impl TaskId {
    fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}

impl FromStr for TaskId {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

/// Who a request comes from: a panel, or the user (a control-socket call
/// that names no panel). A claim — the boundary is access to the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Principal {
    User,
    Panel(PanelId),
}

/// Who caused a change: a [`Principal`], or caucus itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Actor {
    User,
    Panel(PanelId),
    Caucus,
}

impl From<Principal> for Actor {
    fn from(p: Principal) -> Self {
        match p {
            Principal::User => Self::User,
            Principal::Panel(id) => Self::Panel(id),
        }
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Actor::from(*self).fmt(f)
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User => f.write_str("user"),
            Self::Caucus => f.write_str("caucus"),
            Self::Panel(id) => id.fmt(f),
        }
    }
}

impl Serialize for Principal {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Principal {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        if raw == "user" {
            return Ok(Self::User);
        }
        raw.parse()
            .map(Self::Panel)
            .map_err(|e| serde::de::Error::custom(format!("principal `{raw}`: {e}")))
    }
}

impl Serialize for Actor {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Actor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        match raw.as_str() {
            "user" => Ok(Self::User),
            "caucus" => Ok(Self::Caucus),
            _ => raw
                .parse()
                .map(Self::Panel)
                .map_err(|e| serde::de::Error::custom(format!("actor `{raw}`: {e}"))),
        }
    }
}

/// What the assignee may report. There is no `Submitted` (only creation
/// makes one) and no `Canceled` (only the delegator or the user cancels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    Working,
    InputRequired,
    AuthRequired,
    Completed,
    Failed,
    Rejected,
}

impl Report {
    /// The report for a wire state, or `None` for one an assignee cannot
    /// report.
    pub fn from_state(state: TaskState) -> Option<Self> {
        Some(match state {
            TaskState::Working => Self::Working,
            TaskState::InputRequired => Self::InputRequired,
            TaskState::AuthRequired => Self::AuthRequired,
            TaskState::Completed => Self::Completed,
            TaskState::Failed => Self::Failed,
            TaskState::Rejected => Self::Rejected,
            TaskState::Unspecified | TaskState::Submitted | TaskState::Canceled => return None,
        })
    }
}

/// The states a task can still leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenState {
    Submitted,
    Working,
    InputRequired,
    AuthRequired,
}

/// The states a task never leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalState {
    Completed,
    Failed,
    Canceled,
    Rejected,
}

impl From<OpenState> for TaskState {
    fn from(s: OpenState) -> Self {
        match s {
            OpenState::Submitted => Self::Submitted,
            OpenState::Working => Self::Working,
            OpenState::InputRequired => Self::InputRequired,
            OpenState::AuthRequired => Self::AuthRequired,
        }
    }
}

impl From<TerminalState> for TaskState {
    fn from(s: TerminalState) -> Self {
        match s {
            TerminalState::Completed => Self::Completed,
            TerminalState::Failed => Self::Failed,
            TerminalState::Canceled => Self::Canceled,
            TerminalState::Rejected => Self::Rejected,
        }
    }
}

/// What every task has, open or closed.
#[derive(Debug, Clone)]
struct Common {
    id: TaskId,
    context_id: String,
    /// The panel the task is assigned to.
    tenant: PanelId,
    /// Its role when the task was made: the name reports on the task go by,
    /// also once the panel is gone.
    tenant_role: String,
    delegator: Principal,
    created_at: DateTime<Utc>,
    status_message: Option<Message>,
    status_at: DateTime<Utc>,
    history: Vec<Message>,
    artifacts: Vec<Artifact>,
    /// The number of the current status: 0 when created, one more at every
    /// status set. Unlike `status_at` it never repeats within a task.
    status_seq: u64,
    /// The `status_seq` of the last status the delegator was told of.
    /// caucus bookkeeping, not task state: written on closed tasks too.
    reported: u64,
    /// One more than every task this store created before it: the creation
    /// order `created_at` cannot give within a millisecond. 0 on a task from
    /// before it was kept, which sorts first, as it is older.
    created_seq: u64,
}

impl Common {
    /// Creation order: `created_seq`, then `created_at` and the id for tasks
    /// from before `created_seq` was kept.
    fn creation_order(&self) -> (u64, DateTime<Utc>, TaskId) {
        (self.created_seq, self.created_at, self.id)
    }

    /// Whether `panel` holds or delegated this task.
    fn names(&self, panel: PanelId) -> bool {
        self.tenant == panel || self.delegator == Principal::Panel(panel)
    }

    /// Re-address the task after its panel came back under a new id (resume,
    /// restart). Touches the panel ids only — never the A2A task.
    fn rebind(&mut self, old: PanelId, new: PanelId) -> bool {
        let mut changed = false;
        if self.tenant == old {
            self.tenant = new;
            changed = true;
        }
        if self.delegator == Principal::Panel(old) {
            self.delegator = Principal::Panel(new);
            changed = true;
        }
        changed
    }

    fn status(&self, state: TaskState) -> TaskStatus {
        TaskStatus {
            state,
            message: self.status_message.clone(),
            timestamp: self.status_at,
        }
    }

    fn task(&self, state: TaskState) -> Task {
        Task {
            id: self.id.to_string(),
            context_id: self.context_id.clone(),
            status: self.status(state),
            artifacts: Some(self.artifacts.clone()),
            history: Some(self.history.clone()),
        }
    }

    /// Messages from the delegator side, in order — what the assignee is
    /// sent.
    fn instructions(&self) -> impl Iterator<Item = &Message> {
        self.history.iter().filter(|m| m.role == Role::User)
    }
}

/// A task that can still change.
#[derive(Debug, Clone)]
struct OpenTask {
    common: Common,
    state: OpenState,
    /// How many of [`Common::instructions`] have reached the assignee.
    delivered: usize,
    /// `delivered` as it was when caucus last reminded the assignee; a
    /// reminder is owed at most once per instruction.
    reminded: usize,
}

impl OpenTask {
    fn set(&mut self, state: OpenState, message: Option<Message>, at: DateTime<Utc>) {
        self.state = state;
        self.set_status_message(message, at);
    }

    fn set_status_message(&mut self, message: Option<Message>, at: DateTime<Utc>) {
        if let Some(m) = &message {
            self.common.history.push(m.clone());
        }
        self.common.status_message = message;
        self.common.status_at = at;
        self.common.status_seq += 1;
    }

    fn close(
        mut self,
        state: TerminalState,
        message: Option<Message>,
        at: DateTime<Utc>,
    ) -> ClosedTask {
        self.set_status_message(message, at);
        ClosedTask {
            common: self.common,
            state,
        }
    }
}

/// A task in a terminal state. Nothing can change it.
#[derive(Debug, Clone)]
struct ClosedTask {
    common: Common,
    state: TerminalState,
}

#[derive(Debug, Clone)]
enum Entry {
    Open(OpenTask),
    Closed(ClosedTask),
}

impl Entry {
    fn common(&self) -> &Common {
        match self {
            Self::Open(t) => &t.common,
            Self::Closed(t) => &t.common,
        }
    }

    fn common_mut(&mut self) -> &mut Common {
        match self {
            Self::Open(t) => &mut t.common,
            Self::Closed(t) => &mut t.common,
        }
    }

    fn state(&self) -> TaskState {
        match self {
            Self::Open(t) => t.state.into(),
            Self::Closed(t) => t.state.into(),
        }
    }

    fn info(&self) -> TaskInfo {
        let c = self.common();
        TaskInfo {
            id: c.id,
            tenant: c.tenant,
            tenant_role: c.tenant_role.clone(),
            delegator: c.delegator,
            state: self.state(),
            status_at: c.status_at,
            status_seq: c.status_seq,
            delivered: match self {
                Self::Open(t) => t.delivered,
                Self::Closed(_) => 0,
            },
            task: c.task(self.state()),
        }
    }
}

impl TaskInfo {
    /// What reports on the task call its assignee: its role.
    pub fn assignee_label(&self) -> &str {
        if self.tenant_role.is_empty() {
            "panel"
        } else {
            &self.tenant_role
        }
    }
}

/// A read-only copy of one task.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskInfo {
    pub id: TaskId,
    pub tenant: PanelId,
    /// The assignee's role when the task was made; empty on a task from
    /// before it was kept.
    pub tenant_role: String,
    pub delegator: Principal,
    pub state: TaskState,
    pub status_at: DateTime<Utc>,
    /// The number of the current status, for [`TaskStore::mark_reported`].
    pub status_seq: u64,
    /// How many of its instructions the assignee has been sent; 0 once the
    /// task is closed (closed tasks keep no delivery bookkeeping).
    pub delivered: usize,
    /// The A2A task, with every artifact and the whole history.
    pub task: Task,
}

/// What one mutation changed, for the multiplexer to publish and deliver.
#[derive(Debug, Clone, PartialEq)]
pub struct Delta {
    pub task_id: TaskId,
    pub tenant: PanelId,
    pub delegator: Principal,
    pub by: Actor,
    /// The state before, `None` for a task just created.
    pub before: Option<TaskState>,
    pub after: TaskState,
    /// The change as A2A stream items, in order.
    pub updates: Vec<StreamResponse>,
}

/// An artifact as an assignee reports it; caucus assigns its id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewArtifact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub parts: Vec<Part>,
}

/// An assignee's report on the wire, the one shape both ways in carry
/// (`docs/design.md` §13.7): the control socket's `task_update` params and
/// the signal line `caucus task update` posts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportParams {
    pub task: String,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<NewArtifact>,
}

/// A report caucus can apply: [`ReportParams`] with a state an assignee
/// may report.
#[derive(Debug, Clone, PartialEq)]
pub struct AssigneeReport {
    pub task: String,
    pub report: Report,
    pub text: Option<String>,
    pub artifacts: Vec<NewArtifact>,
}

impl ReportParams {
    /// The report, or why an assignee cannot make it.
    pub fn decode(self) -> Result<AssigneeReport, String> {
        let report = Report::from_state(self.state).ok_or_else(|| {
            format!(
                "an assignee cannot report {}; it reports working, input-required, \
                 auth-required, completed, failed or rejected",
                self.state.as_str()
            )
        })?;
        Ok(AssigneeReport {
            task: self.task,
            report,
            text: self.text.filter(|t| !t.is_empty()),
            artifacts: self.artifacts,
        })
    }
}

/// An instruction the assignee has not been sent yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Undelivered {
    pub task_id: TaskId,
    pub tenant: PanelId,
    pub delegator: Principal,
    pub created_at: DateTime<Utc>,
    /// `delivered` once this message has gone out ([`TaskStore::mark_delivered`]).
    /// The message itself is [`TaskStore::instruction`]`(task_id, upto)`,
    /// read only for the one envelope sent: the scan runs every tick.
    pub upto: usize,
}

/// A settled status owed its delegator ([`TaskStore::owed_reports`]): ids
/// only, as the scan runs every tick; the report is built from
/// [`TaskStore::info`] for the one envelope sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwedReport {
    pub task: TaskId,
    pub delegator: Principal,
    /// The `status_seq` owed.
    pub seq: u64,
}

/// Why a store operation was refused. Each maps to one binding error code
/// (`docs/design.md` §13.4).
#[derive(Debug, Error)]
pub enum TaskError {
    #[error("no such task: {0}")]
    NotFound(String),
    #[error("task {id} is {} and cannot be canceled", .state.words())]
    NotCancelable { id: TaskId, state: TaskState },
    #[error("task {id} is {} and accepts nothing more", .state.words())]
    Terminal { id: TaskId, state: TaskState },
    #[error("{0}")]
    PermissionDenied(String),
    /// A panel named itself as a new task's assignee: caucus does not
    /// support it (A2A `UnsupportedOperationError`).
    #[error(
        "panel {0} cannot hand a task to itself; do the work in this turn, or delegate to another panel"
    )]
    SelfDelegation(PanelId),
    #[error("{0}")]
    InvalidParams(String),
    #[error("{0}")]
    ContentTypeNotSupported(String),
    #[error("write task file: {0}")]
    Io(#[from] std::io::Error),
}

/// The on-disk form of one task.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskFile {
    task: Task,
    tenant: PanelId,
    #[serde(default)]
    tenant_role: String,
    delegator: Principal,
    created_at: DateTime<Utc>,
    #[serde(default)]
    delivered: usize,
    #[serde(default)]
    reminded: usize,
    #[serde(default)]
    status_seq: u64,
    #[serde(default)]
    reported: u64,
    #[serde(default)]
    created_seq: u64,
}

impl TaskFile {
    fn of(entry: &Entry) -> Self {
        let c = entry.common();
        let (delivered, reminded) = match entry {
            Entry::Open(t) => (t.delivered, t.reminded),
            Entry::Closed(_) => (0, 0),
        };
        Self {
            task: c.task(entry.state()),
            tenant: c.tenant,
            tenant_role: c.tenant_role.clone(),
            delegator: c.delegator,
            created_at: c.created_at,
            delivered,
            reminded,
            status_seq: c.status_seq,
            reported: c.reported,
            created_seq: c.created_seq,
        }
    }

    fn into_entry(self) -> Result<Entry, String> {
        let id: TaskId = self
            .task
            .id
            .parse()
            .map_err(|e| format!("task id `{}`: {e}", self.task.id))?;
        let common = Common {
            id,
            context_id: self.task.context_id,
            tenant: self.tenant,
            tenant_role: self.tenant_role,
            delegator: self.delegator,
            created_at: self.created_at,
            status_message: self.task.status.message,
            status_at: self.task.status.timestamp,
            history: self.task.history.unwrap_or_default(),
            artifacts: self.task.artifacts.unwrap_or_default(),
            status_seq: self.status_seq,
            reported: self.reported,
            created_seq: self.created_seq,
        };
        let open = |state| {
            Ok(Entry::Open(OpenTask {
                common: common.clone(),
                state,
                delivered: self.delivered,
                reminded: self.reminded,
            }))
        };
        let closed = |state| {
            Ok(Entry::Closed(ClosedTask {
                common: common.clone(),
                state,
            }))
        };
        match self.task.status.state {
            TaskState::Submitted => open(OpenState::Submitted),
            TaskState::Working => open(OpenState::Working),
            TaskState::InputRequired => open(OpenState::InputRequired),
            TaskState::AuthRequired => open(OpenState::AuthRequired),
            TaskState::Completed => closed(TerminalState::Completed),
            TaskState::Failed => closed(TerminalState::Failed),
            TaskState::Canceled => closed(TerminalState::Canceled),
            TaskState::Rejected => closed(TerminalState::Rejected),
            TaskState::Unspecified => Err("task state TASK_STATE_UNSPECIFIED".to_string()),
        }
    }
}

/// Every task of one session.
#[derive(Debug)]
pub struct TaskStore {
    dir: PathBuf,
    tasks: HashMap<TaskId, Entry>,
    /// The `created_seq` the next task gets.
    next_created: u64,
    /// Tasks moved to a panel's new id, `(old, new)`, that no session record
    /// names yet: kept in [`REBINDS_FILE`] until [`Self::confirm_rebinds`].
    rebinds: Vec<(PanelId, PanelId)>,
}

/// The moves of tasks to new panel ids not yet in a session record. Tasks
/// move before the record is written, so a crash in between leaves them on
/// ids no record names; [`TaskStore::undo_unconfirmed_rebinds`] moves them
/// back from this file. Not `.json`, so it is not read as a task.
const REBINDS_FILE: &str = "rebinds";

impl TaskStore {
    /// Open the store under `session_root`, creating `tasks/` and reading
    /// every task already there. A file that does not read is skipped with a
    /// warning, not fatal: one damaged task must not stop the session.
    pub fn open(session_root: &Path) -> std::io::Result<Self> {
        let dir = session_root.join(TASKS_DIR);
        std::fs::create_dir_all(&dir)?;
        let mut tasks = HashMap::new();
        for dirent in std::fs::read_dir(&dir)? {
            let path = dirent?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let loaded = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|raw| serde_json::from_str::<TaskFile>(&raw).map_err(|e| e.to_string()))
                .and_then(TaskFile::into_entry);
            match loaded {
                Ok(entry) => {
                    tasks.insert(entry.common().id, entry);
                }
                Err(err) => warn!(path = %path.display(), %err, "skipping unreadable task file"),
            }
        }
        let next_created = tasks
            .values()
            .map(|e| e.common().created_seq)
            .max()
            .unwrap_or(0)
            + 1;
        let path = dir.join(REBINDS_FILE);
        let rebinds = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|err| {
                warn!(path = %path.display(), %err, "unreadable task rebind journal; ignored");
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        Ok(Self {
            dir,
            tasks,
            next_created,
            rebinds,
        })
    }

    /// On resume, before any panel is back: move back the tasks of every
    /// rebind left unconfirmed, newest first, unless `in_record` says the
    /// session record already names its new id (the record was written, the
    /// journal's removal was not). Tasks then name the ids the record holds,
    /// those created on a new id meanwhile included, and the resume rebinds
    /// them from there. The journal goes once the next record is written.
    pub fn undo_unconfirmed_rebinds(&mut self, in_record: impl Fn(PanelId) -> bool) {
        for (old, new) in self.rebinds.clone().into_iter().rev() {
            if in_record(new) {
                continue;
            }
            let moved = self.move_tasks(new, old);
            warn!(%new, %old, moved, "moved tasks back from an unconfirmed rebind");
        }
    }

    /// The session record now names every panel's current id: the rebinds
    /// so far need no undoing.
    pub fn confirm_rebinds(&mut self) {
        if self.rebinds.is_empty() {
            return;
        }
        let path = self.dir.join(REBINDS_FILE);
        match std::fs::remove_file(&path) {
            Ok(()) => self.rebinds.clear(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => self.rebinds.clear(),
            Err(err) => warn!(path = %path.display(), %err, "task rebind journal not removed"),
        }
    }

    fn path(&self, id: TaskId) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Write `entry`, then make it the task's value. On a failed write the
    /// store is unchanged.
    fn commit(&mut self, entry: Entry) -> std::io::Result<()> {
        self.write_file(&entry)?;
        self.tasks.insert(entry.common().id, entry);
        Ok(())
    }

    /// Record that something already happened to a task — an envelope was
    /// written, a reminder sent. Memory takes it even when the file write
    /// fails, so the deed is not done again in this process; the file
    /// catches up on the task's next write, and a crash before that only
    /// repeats it once.
    fn commit_mark(&mut self, entry: Entry) -> std::io::Result<()> {
        let written = self.write_file(&entry);
        self.tasks.insert(entry.common().id, entry);
        written
    }

    fn write_file(&self, entry: &Entry) -> std::io::Result<()> {
        let path = self.path(entry.common().id);
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(&TaskFile::of(entry))?;
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &path)
    }

    fn lookup(&self, raw: &str) -> Result<&Entry, TaskError> {
        raw.parse::<TaskId>()
            .ok()
            .and_then(|id| self.tasks.get(&id))
            .ok_or_else(|| TaskError::NotFound(raw.to_string()))
    }

    /// One task, or `None`.
    pub fn get(&self, raw: &str) -> Option<TaskInfo> {
        self.lookup(raw).ok().map(Entry::info)
    }

    /// Create a task assigned to `tenant`, delegated by `delegator`, from its
    /// first message. The task starts `submitted`.
    pub fn create(
        &mut self,
        tenant: PanelId,
        tenant_role: &str,
        delegator: Principal,
        mut message: Message,
        now: DateTime<Utc>,
    ) -> Result<Delta, TaskError> {
        let now = wire_time(now);
        validate_inbound(&message)?;
        if message.task_id.is_some() {
            return Err(TaskError::InvalidParams(
                "a new task's message carries no taskId".into(),
            ));
        }
        if delegator == Principal::Panel(tenant) {
            return Err(TaskError::SelfDelegation(tenant));
        }
        let id = TaskId::new();
        let context_id = message
            .context_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        message.task_id = Some(id.to_string());
        message.context_id = Some(context_id.clone());
        let entry = Entry::Open(OpenTask {
            common: Common {
                id,
                context_id,
                tenant,
                tenant_role: tenant_role.to_string(),
                delegator,
                created_at: now,
                status_message: None,
                status_at: now,
                history: vec![message],
                artifacts: Vec::new(),
                status_seq: 0,
                reported: 0,
                created_seq: self.next_created,
            },
            state: OpenState::Submitted,
            delivered: 0,
            reminded: 0,
        });
        self.next_created += 1;
        let task = entry.info().task;
        self.commit(entry)?;
        Ok(Delta {
            task_id: id,
            tenant,
            delegator,
            by: delegator.into(),
            before: None,
            after: TaskState::Submitted,
            updates: vec![StreamResponse::Task(Box::new(task))],
        })
    }

    /// The assignee `by` reports `report`, with an optional one-line status
    /// `text` and artifacts. Refused unless `by` is the task's assignee and
    /// the task is open.
    pub fn report(
        &mut self,
        raw: &str,
        by: PanelId,
        report: Report,
        text: Option<String>,
        artifacts: Vec<NewArtifact>,
        now: DateTime<Utc>,
    ) -> Result<Delta, TaskError> {
        let now = wire_time(now);
        let open = match self.lookup(raw)? {
            Entry::Closed(t) => {
                return Err(TaskError::Terminal {
                    id: t.common.id,
                    state: t.state.into(),
                });
            }
            Entry::Open(t) => t,
        };
        if open.common.tenant != by {
            return Err(TaskError::PermissionDenied(format!(
                "panel {by} is not the assignee of task {}; only its assignee reports on it",
                open.common.id
            )));
        }
        for a in &artifacts {
            validate_parts(&a.parts, "an artifact")?;
        }
        let before: TaskState = open.state.into();
        let common = &open.common;
        let message = text.map(|text| Message {
            message_id: Uuid::new_v4().to_string(),
            context_id: Some(common.context_id.clone()),
            task_id: Some(common.id.to_string()),
            role: Role::Agent,
            parts: vec![Part::text(text)],
            metadata: None,
            extensions: Vec::new(),
            reference_task_ids: Vec::new(),
        });
        let artifacts: Vec<Artifact> = artifacts
            .into_iter()
            .map(|a| Artifact {
                artifact_id: Uuid::new_v4().to_string(),
                name: a.name,
                description: None,
                parts: a.parts,
                metadata: None,
                extensions: Vec::new(),
            })
            .collect();
        let mut next = open.clone();
        next.common.artifacts.extend(artifacts.iter().cloned());
        let entry = match report {
            Report::Working => Entry::Open(set(next, OpenState::Working, message, now)),
            Report::InputRequired => Entry::Open(set(next, OpenState::InputRequired, message, now)),
            Report::AuthRequired => Entry::Open(set(next, OpenState::AuthRequired, message, now)),
            Report::Completed => Entry::Closed(next.close(TerminalState::Completed, message, now)),
            Report::Failed => Entry::Closed(next.close(TerminalState::Failed, message, now)),
            Report::Rejected => Entry::Closed(next.close(TerminalState::Rejected, message, now)),
        };
        let (task_id, context_id) = (entry.common().id, entry.common().context_id.clone());
        let mut updates: Vec<StreamResponse> = artifacts
            .into_iter()
            .map(|artifact| {
                StreamResponse::ArtifactUpdate(Box::new(TaskArtifactUpdateEvent {
                    task_id: task_id.to_string(),
                    context_id: context_id.clone(),
                    artifact,
                    append: false,
                    last_chunk: true,
                }))
            })
            .collect();
        updates.push(status_update(&entry));
        let delta = Delta {
            task_id,
            tenant: entry.common().tenant,
            delegator: entry.common().delegator,
            by: Actor::Panel(by),
            before: Some(before),
            after: entry.state(),
            updates,
        };
        self.commit(entry)?;
        Ok(delta)
    }

    /// A further message on an open task from its delegator or the user — an
    /// answer to `input required` (which resumes `working`) or a follow-up
    /// (the state is kept).
    pub fn message(
        &mut self,
        raw: &str,
        by: Principal,
        mut message: Message,
        now: DateTime<Utc>,
    ) -> Result<Delta, TaskError> {
        let now = wire_time(now);
        let open = match self.lookup(raw)? {
            Entry::Closed(t) => {
                return Err(TaskError::Terminal {
                    id: t.common.id,
                    state: t.state.into(),
                });
            }
            Entry::Open(t) => t,
        };
        check_delegator(&open.common, by, "send it a message")?;
        validate_inbound(&message)?;
        if let Some(context) = &message.context_id
            && *context != open.common.context_id
        {
            return Err(TaskError::InvalidParams(format!(
                "contextId `{context}` is not task {}'s context",
                open.common.id
            )));
        }
        message.task_id = Some(open.common.id.to_string());
        message.context_id = Some(open.common.context_id.clone());
        let before: TaskState = open.state.into();
        let mut next = open.clone();
        next.common.history.push(message.clone());
        let mut updates = vec![StreamResponse::Message(Box::new(message))];
        // An answer resumes input-required. Auth-required waits on an
        // approval given outside the conversation (the beamline gate's
        // card), and the assignee's own `working` report resumes it.
        if next.state == OpenState::InputRequired {
            next.set(OpenState::Working, None, now);
        }
        let entry = Entry::Open(next);
        if entry.state() != before {
            updates.push(status_update(&entry));
        }
        let delta = Delta {
            task_id: entry.common().id,
            tenant: entry.common().tenant,
            delegator: entry.common().delegator,
            by: by.into(),
            before: Some(before),
            after: entry.state(),
            updates,
        };
        self.commit(entry)?;
        Ok(delta)
    }

    /// Cancel an open task. Only its delegator or the user may.
    pub fn cancel(
        &mut self,
        raw: &str,
        by: Principal,
        now: DateTime<Utc>,
    ) -> Result<Delta, TaskError> {
        let now = wire_time(now);
        let open = match self.lookup(raw)? {
            Entry::Closed(t) => {
                return Err(TaskError::NotCancelable {
                    id: t.common.id,
                    state: t.state.into(),
                });
            }
            Entry::Open(t) => t,
        };
        check_delegator(&open.common, by, "cancel it")?;
        let before: TaskState = open.state.into();
        let mut closed = open.clone().close(TerminalState::Canceled, None, now);
        // A delegator that cancels knows it; only a cancel by someone else
        // (the user) is a report it is owed.
        if by == closed.common.delegator {
            closed.common.reported = closed.common.status_seq;
        }
        let entry = Entry::Closed(closed);
        let delta = Delta {
            task_id: entry.common().id,
            tenant: entry.common().tenant,
            delegator: entry.common().delegator,
            by: by.into(),
            before: Some(before),
            after: entry.state(),
            updates: vec![status_update(&entry)],
        };
        self.commit(entry)?;
        Ok(delta)
    }

    /// Close what `panel`, gone for good, leaves behind (`fate` says how:
    /// "was killed"), so no one waits on it forever: the open tasks assigned
    /// to it fail, the open tasks it delegated are canceled, and the reports
    /// owed to it are marked told, as no one is left to read them. All by
    /// caucus; a task whose write fails stays as it was and is logged.
    pub fn close_tasks_of(&mut self, panel: PanelId, fate: &str, now: DateTime<Utc>) -> Vec<Delta> {
        let now = wire_time(now);
        let gone = Principal::Panel(panel);
        let touched: Vec<Entry> = self
            .tasks
            .values()
            .filter(|e| e.common().tenant == panel || e.common().delegator == gone)
            .cloned()
            .collect();
        let mut deltas = Vec::new();
        for entry in touched {
            let before = entry.state();
            let task = match entry {
                Entry::Open(task) => task,
                Entry::Closed(t) => {
                    if t.common.delegator == gone
                        && let Err(err) = self.mark_reported(t.common.id, t.common.status_seq)
                    {
                        warn!(task = %t.common.id, %err, "could not retire a report owed to a gone panel");
                    }
                    continue;
                }
            };
            let (state, text) = if task.common.tenant == panel {
                (
                    TerminalState::Failed,
                    format!("caucus: the assignee panel {fate}"),
                )
            } else {
                (
                    TerminalState::Canceled,
                    format!("caucus: the delegating panel {fate}"),
                )
            };
            let mut closed = closed_by_caucus(task, state, text, now);
            if closed.common.delegator == gone {
                closed.common.reported = closed.common.status_seq;
            }
            let entry = Entry::Closed(closed);
            let delta = Delta {
                task_id: entry.common().id,
                tenant: entry.common().tenant,
                delegator: entry.common().delegator,
                by: Actor::Caucus,
                before: Some(before),
                after: entry.state(),
                updates: vec![status_update(&entry)],
            };
            match self.commit(entry) {
                Ok(()) => deltas.push(delta),
                Err(err) => {
                    warn!(task = %delta.task_id, %err, "could not close the task of a gone panel")
                }
            }
        }
        deltas
    }

    /// Fail the open task `task` by caucus, saying `why`: an instruction of
    /// it went undelivered and is not sent again. `None` once it is closed.
    pub fn fail_undelivered(
        &mut self,
        task: TaskId,
        why: &str,
        now: DateTime<Utc>,
    ) -> std::io::Result<Option<Delta>> {
        let Some(Entry::Open(open)) = self.tasks.get(&task) else {
            return Ok(None);
        };
        let before: TaskState = open.state.into();
        let text = format!("caucus: {why}");
        let closed = closed_by_caucus(open.clone(), TerminalState::Failed, text, wire_time(now));
        let entry = Entry::Closed(closed);
        let delta = Delta {
            task_id: entry.common().id,
            tenant: entry.common().tenant,
            delegator: entry.common().delegator,
            by: Actor::Caucus,
            before: Some(before),
            after: entry.state(),
            updates: vec![status_update(&entry)],
        };
        self.commit(entry)?;
        Ok(Some(delta))
    }

    /// Re-address every task that names `old` (as assignee or delegator) to
    /// `new`: the panel came back under a new id. When it did not resume its
    /// conversation (`resumed` false), it has seen none of the instructions
    /// of the open tasks it holds, so they are owed again, reminder included.
    /// Returns how many tasks were moved; a task whose write fails keeps the
    /// old id and is logged.
    pub fn rebind(&mut self, old: PanelId, new: PanelId, resumed: bool) -> usize {
        self.rebinds.push((old, new));
        if let Err(err) = self.write_rebinds() {
            warn!(%old, %new, %err, "task rebind journal not written; a crash now strands the tasks");
        }
        let moved = self.move_tasks(old, new);
        if !resumed {
            let fresh: Vec<Entry> = self
                .tasks
                .values()
                .filter(|e| matches!(e, Entry::Open(t) if t.common.tenant == new))
                .cloned()
                .collect();
            for mut entry in fresh {
                if let Entry::Open(task) = &mut entry {
                    task.delivered = 0;
                    task.reminded = 0;
                }
                let id = entry.common().id;
                if let Err(err) = self.commit(entry) {
                    warn!(task = %id, %err, "could not owe a fresh panel its instructions again");
                }
            }
        }
        moved
    }

    /// Re-address every task naming `old` to `new`. Returns how many moved;
    /// a task whose write fails keeps `old` and is logged.
    fn move_tasks(&mut self, old: PanelId, new: PanelId) -> usize {
        let named: Vec<Entry> = self
            .tasks
            .values()
            .filter(|e| e.common().names(old))
            .cloned()
            .collect();
        let mut moved = 0;
        for mut entry in named {
            entry.common_mut().rebind(old, new);
            let id = entry.common().id;
            match self.commit(entry) {
                Ok(()) => moved += 1,
                Err(err) => {
                    warn!(task = %id, %err, "could not re-address a task to its panel's new id")
                }
            }
        }
        moved
    }

    fn write_rebinds(&self) -> std::io::Result<()> {
        let path = self.dir.join(REBINDS_FILE);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&self.rebinds)?)?;
        std::fs::rename(&tmp, &path)
    }

    /// Every instruction not yet sent to its assignee, oldest task first and
    /// each task's in order.
    pub fn undelivered(&self) -> Vec<Undelivered> {
        let mut open: Vec<&OpenTask> = self
            .tasks
            .values()
            .filter_map(|e| match e {
                Entry::Open(t) => Some(t),
                Entry::Closed(_) => None,
            })
            .collect();
        open.sort_by_key(|t| t.common.creation_order());
        let mut out = Vec::new();
        for t in open {
            for i in (0..t.common.instructions().count()).skip(t.delivered) {
                out.push(Undelivered {
                    task_id: t.common.id,
                    tenant: t.common.tenant,
                    delegator: t.common.delegator,
                    created_at: t.common.created_at,
                    upto: i + 1,
                });
            }
        }
        out
    }

    /// Instruction number `upto` (from 1) of the open task `task`.
    pub fn instruction(&self, task: TaskId, upto: usize) -> Option<Message> {
        match self.tasks.get(&task)? {
            Entry::Open(t) => t.common.instructions().nth(upto.checked_sub(1)?).cloned(),
            Entry::Closed(_) => None,
        }
    }

    /// One task by id, or `None`.
    pub fn info(&self, task: TaskId) -> Option<TaskInfo> {
        self.tasks.get(&task).map(Entry::info)
    }

    /// Record that the assignee has been sent `task`'s instructions up to
    /// `upto`. A closed task needs no delivery bookkeeping: `Ok` and no write.
    pub fn mark_delivered(&mut self, task: TaskId, upto: usize) -> std::io::Result<()> {
        let Some(Entry::Open(open)) = self.tasks.get(&task) else {
            return Ok(());
        };
        if open.delivered >= upto {
            return Ok(());
        }
        let mut next = open.clone();
        next.delivered = upto;
        self.commit_mark(Entry::Open(next))
    }

    /// Open tasks assigned to `panel` that are owed a reminder: still
    /// submitted or working with every instruction delivered, and not yet
    /// reminded since the last one.
    pub fn owed_reminder(&self, panel: PanelId) -> Vec<TaskId> {
        let mut owed: Vec<&OpenTask> = self
            .tasks
            .values()
            .filter_map(|e| match e {
                Entry::Open(t)
                    if t.common.tenant == panel
                        && matches!(t.state, OpenState::Submitted | OpenState::Working)
                        && t.delivered > 0
                        && t.delivered == t.common.instructions().count()
                        && t.reminded < t.delivered =>
                {
                    Some(t)
                }
                _ => None,
            })
            .collect();
        owed.sort_by_key(|t| t.common.creation_order());
        owed.into_iter().map(|t| t.common.id).collect()
    }

    /// Record that caucus reminded `task`'s assignee for its first `upto`
    /// instructions. The mark only moves forward.
    pub fn mark_reminded(&mut self, task: TaskId, upto: usize) -> std::io::Result<()> {
        let Some(Entry::Open(open)) = self.tasks.get(&task) else {
            return Ok(());
        };
        if open.reminded >= upto {
            return Ok(());
        }
        let mut next = open.clone();
        next.reminded = upto;
        self.commit_mark(Entry::Open(next))
    }

    /// Tasks a panel delegated whose latest status is settled and not yet
    /// reported to that panel, oldest status first. The user's tasks are
    /// told by the event feed, so they are never owed.
    pub fn owed_reports(&self) -> Vec<OwedReport> {
        let mut owed: Vec<&Entry> = self
            .tasks
            .values()
            .filter(|e| {
                let c = e.common();
                matches!(c.delegator, Principal::Panel(_))
                    && e.state().is_settled()
                    && c.reported != c.status_seq
            })
            .collect();
        owed.sort_by_key(|e| (e.common().status_at, e.common().creation_order()));
        owed.into_iter()
            .map(|e| OwedReport {
                task: e.common().id,
                delegator: e.common().delegator,
                seq: e.common().status_seq,
            })
            .collect()
    }

    /// Open tasks `delegator` delegated that have not settled — still in
    /// the assignee's hands — oldest first.
    pub fn running_delegated_by(&self, delegator: Principal) -> Vec<TaskInfo> {
        let mut running: Vec<&Entry> = self
            .tasks
            .values()
            .filter(|e| e.common().delegator == delegator && !e.state().is_settled())
            .collect();
        running.sort_by_key(|e| (e.common().status_at, e.common().creation_order()));
        running.into_iter().map(Entry::info).collect()
    }

    /// Record that the delegator has been told of `task`'s status number
    /// `seq`. A status set since then is still owed. The mark only moves
    /// forward: a late acknowledgment of an older status leaves a newer mark
    /// standing, so the newer report is not owed, and sent, again.
    pub fn mark_reported(&mut self, task: TaskId, seq: u64) -> std::io::Result<()> {
        let Some(entry) = self.tasks.get(&task) else {
            return Ok(());
        };
        if entry.common().reported >= seq {
            return Ok(());
        }
        let mut next = entry.clone();
        next.common_mut().reported = seq;
        self.commit_mark(next)
    }

    /// Whether `panel` holds a task that has not settled: work it was
    /// handed and owes a report on. An input- or auth-required task waits on
    /// its delegator, not on `panel`.
    pub fn has_running_assigned_to(&self, panel: PanelId) -> bool {
        self.tasks
            .values()
            .any(|e| !e.state().is_settled() && e.common().tenant == panel)
    }

    /// Whether `panel` delegated a task that has not settled — it is waiting
    /// on that work, so ending its turn is not a stall. A delegated task that
    /// asks for input waits on `panel` instead.
    pub fn has_running_delegated_by(&self, panel: PanelId) -> bool {
        self.tasks
            .values()
            .any(|e| !e.state().is_settled() && e.common().delegator == Principal::Panel(panel))
    }

    /// Every task, read-only.
    pub fn all(&self) -> impl Iterator<Item = TaskInfo> + '_ {
        self.tasks.values().map(Entry::info)
    }

    /// `ListTasks` (§3.1.4): filter, sort by status time (newest first, id
    /// breaking ties), page by cursor. `tenant` is the already-resolved
    /// assignee filter.
    pub fn list(
        &self,
        tenant: Option<PanelId>,
        req: &ListTasksRequest,
    ) -> Result<(Vec<Task>, String, i32, i32), TaskError> {
        let page_size = req.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
        if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
            return Err(TaskError::InvalidParams(format!(
                "pageSize {page_size} is outside 1..={MAX_PAGE_SIZE}"
            )));
        }
        let after =
            match &req.page_token {
                None => None,
                Some(token) => Some(parse_page_token(token).ok_or_else(|| {
                    TaskError::InvalidParams(format!("invalid pageToken `{token}`"))
                })?),
            };
        let status = req.status.filter(|s| *s != TaskState::Unspecified);
        let mut rows: Vec<&Entry> = self
            .tasks
            .values()
            .filter(|e| {
                let c = e.common();
                tenant.is_none_or(|t| c.tenant == t)
                    && req
                        .context_id
                        .as_ref()
                        .is_none_or(|ctx| *ctx == c.context_id)
                    && status.is_none_or(|s| e.state() == s)
                    && req.status_timestamp_after.is_none_or(|t| c.status_at >= t)
            })
            .collect();
        rows.sort_by_key(|e| std::cmp::Reverse(sort_key(e)));
        let total = i32::try_from(rows.len()).unwrap_or(i32::MAX);
        let start = match after {
            None => 0,
            Some(cursor) => rows
                .iter()
                .position(|e| sort_key(e) < cursor)
                .unwrap_or(rows.len()),
        };
        let page = &rows[start..rows.len().min(start + page_size as usize)];
        let next = if start + page.len() < rows.len() {
            page.last()
                .map(|e| page_token(sort_key(e)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let include_artifacts = req.include_artifacts.unwrap_or(false);
        let tasks = page
            .iter()
            .map(|e| {
                let mut task = e.info().task.with_history_length(req.history_length);
                if !include_artifacts {
                    task.artifacts = None;
                }
                task
            })
            .collect();
        Ok((tasks, next, page_size, total))
    }
}

/// `now` at the wire's millisecond precision: memory keeps what the task file
/// keeps, or a reread task would differ from the one written.
fn wire_time(now: DateTime<Utc>) -> DateTime<Utc> {
    now.trunc_subsecs(3)
}

fn set(mut t: OpenTask, state: OpenState, message: Option<Message>, at: DateTime<Utc>) -> OpenTask {
    t.set(state, message, at);
    t
}

/// The order `ListTasks` pages in: status time, then id.
fn sort_key(e: &Entry) -> (DateTime<Utc>, TaskId) {
    (e.common().status_at, e.common().id)
}

fn page_token((at, id): (DateTime<Utc>, TaskId)) -> String {
    format!("{}:{id}", at.timestamp_micros())
}

fn parse_page_token(token: &str) -> Option<(DateTime<Utc>, TaskId)> {
    let (micros, id) = token.split_once(':')?;
    let at = DateTime::from_timestamp_micros(micros.parse().ok()?)?;
    Some((at, id.parse().ok()?))
}

/// `task` closed in `state` with caucus's status message `text`.
fn closed_by_caucus(
    task: OpenTask,
    state: TerminalState,
    text: String,
    now: DateTime<Utc>,
) -> ClosedTask {
    let message = Message {
        message_id: Uuid::new_v4().to_string(),
        context_id: Some(task.common.context_id.clone()),
        task_id: Some(task.common.id.to_string()),
        role: Role::Agent,
        parts: vec![Part::text(text)],
        metadata: None,
        extensions: Vec::new(),
        reference_task_ids: Vec::new(),
    };
    task.close(state, Some(message), now)
}

fn status_update(entry: &Entry) -> StreamResponse {
    let c = entry.common();
    StreamResponse::StatusUpdate(Box::new(TaskStatusUpdateEvent {
        task_id: c.id.to_string(),
        context_id: c.context_id.clone(),
        status: c.status(entry.state()),
    }))
}

fn check_delegator(c: &Common, by: Principal, what: &str) -> Result<(), TaskError> {
    if by == Principal::User || by == c.delegator {
        return Ok(());
    }
    Err(TaskError::PermissionDenied(format!(
        "{by} did not delegate task {}; only its delegator ({}) or the user may {what}",
        c.id, c.delegator
    )))
}

/// A message from the delegator side: from the user role, with an id and
/// parts a terminal can show.
fn validate_inbound(message: &Message) -> Result<(), TaskError> {
    if message.role != Role::User {
        return Err(TaskError::InvalidParams(
            "a message to an agent has role ROLE_USER".into(),
        ));
    }
    if message.message_id.is_empty() {
        return Err(TaskError::InvalidParams("messageId is required".into()));
    }
    validate_parts(&message.parts, "a message")
}

fn validate_parts(parts: &[Part], what: &str) -> Result<(), TaskError> {
    if parts.is_empty() {
        return Err(TaskError::InvalidParams(format!(
            "{what} needs at least one part"
        )));
    }
    if parts
        .iter()
        .any(|p| matches!(p.content, PartContent::Raw(_)))
    {
        return Err(TaskError::ContentTypeNotSupported(format!(
            "{what} cannot carry raw bytes: a panel is a terminal; send text, data or a url"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use tempfile::TempDir;

    fn msg(text: &str) -> Message {
        Message {
            message_id: Uuid::new_v4().to_string(),
            context_id: None,
            task_id: None,
            role: Role::User,
            parts: vec![Part::text(text)],
            metadata: None,
            extensions: Vec::new(),
            reference_task_ids: Vec::new(),
        }
    }

    struct Fixture {
        _tmp: TempDir,
        store: TaskStore,
        main: PanelId,
        worker: PanelId,
    }

    fn fixture() -> Fixture {
        let tmp = TempDir::new().unwrap();
        let store = TaskStore::open(tmp.path()).unwrap();
        Fixture {
            _tmp: tmp,
            store,
            main: PanelId::new(),
            worker: PanelId::new(),
        }
    }

    impl Fixture {
        fn create(&mut self) -> String {
            let d = self
                .store
                .create(
                    self.worker,
                    "worker",
                    Principal::Panel(self.main),
                    msg("do it"),
                    Utc::now(),
                )
                .unwrap();
            d.task_id.to_string()
        }

        fn report(&mut self, id: &str, r: Report) -> Result<Delta, TaskError> {
            self.store.report(
                id,
                self.worker,
                r,
                Some(format!("{r:?}")),
                Vec::new(),
                Utc::now(),
            )
        }

        fn state(&self, id: &str) -> TaskState {
            self.store.get(id).unwrap().state
        }
    }

    /// A new task is submitted, stamped with its id and a fresh context, and
    /// its creation is one `task` stream item.
    #[test]
    fn create_starts_submitted_with_unguessable_ids() {
        let mut f = fixture();
        let d = f
            .store
            .create(
                f.worker,
                "worker",
                Principal::Panel(f.main),
                msg("x"),
                Utc::now(),
            )
            .unwrap();
        assert_eq!(d.after, TaskState::Submitted);
        assert_eq!(d.before, None);
        let StreamResponse::Task(task) = &d.updates[0] else {
            panic!("expected a task item");
        };
        assert_eq!(task.id, d.task_id.to_string());
        let first = &task.history.as_ref().unwrap()[0];
        assert_eq!(first.task_id.as_deref(), Some(task.id.as_str()));
        assert_eq!(first.context_id.as_deref(), Some(task.context_id.as_str()));
        assert_eq!(Uuid::parse_str(&task.id).unwrap().get_version_num(), 4);
    }

    /// Every report an assignee can make from each open state is accepted
    /// and lands in the state it names.
    #[test]
    fn every_report_from_every_open_state_is_legal() {
        let open_reports = [Report::Working, Report::InputRequired, Report::AuthRequired];
        let all = [
            Report::Working,
            Report::InputRequired,
            Report::AuthRequired,
            Report::Completed,
            Report::Failed,
            Report::Rejected,
        ];
        // Reach each open state, then try every report from it.
        for reach in [
            None,
            Some(Report::Working),
            Some(Report::InputRequired),
            Some(Report::AuthRequired),
        ] {
            for r in all {
                let mut f = fixture();
                let id = f.create();
                if let Some(reach) = reach {
                    f.report(&id, reach).unwrap();
                }
                let d = f.report(&id, r).unwrap();
                let want = match r {
                    Report::Working => TaskState::Working,
                    Report::InputRequired => TaskState::InputRequired,
                    Report::AuthRequired => TaskState::AuthRequired,
                    Report::Completed => TaskState::Completed,
                    Report::Failed => TaskState::Failed,
                    Report::Rejected => TaskState::Rejected,
                };
                assert_eq!(d.after, want, "{reach:?} then {r:?}");
                assert_eq!(f.state(&id), want);
                assert_eq!(open_reports.contains(&r), !want.is_terminal());
            }
        }
    }

    /// A terminal task refuses a report, a message and a cancel, and stays as
    /// it was.
    #[test]
    fn terminal_tasks_accept_nothing() {
        for end in [
            Report::Completed,
            Report::Failed,
            Report::Rejected,
            Report::Working,
        ] {
            let mut f = fixture();
            let id = f.create();
            let terminal = if end == Report::Working {
                f.store
                    .cancel(&id, Principal::Panel(f.main), Utc::now())
                    .unwrap();
                TaskState::Canceled
            } else {
                f.report(&id, end).unwrap().after
            };
            let before = f.store.get(&id).unwrap();
            assert!(matches!(
                f.report(&id, Report::Working),
                Err(TaskError::Terminal { .. })
            ));
            assert!(matches!(
                f.store
                    .message(&id, Principal::Panel(f.main), msg("more"), Utc::now()),
                Err(TaskError::Terminal { .. })
            ));
            assert!(matches!(
                f.store.cancel(&id, Principal::User, Utc::now()),
                Err(TaskError::NotCancelable { .. })
            ));
            assert_eq!(f.store.get(&id).unwrap(), before);
            assert_eq!(before.state, terminal);
        }
    }

    /// Only the assignee reports; only the delegator or the user cancels or
    /// sends a message.
    #[test]
    fn principals_are_checked() {
        let mut f = fixture();
        let id = f.create();
        let stranger = PanelId::new();
        assert!(matches!(
            f.store
                .report(&id, f.main, Report::Completed, None, Vec::new(), Utc::now()),
            Err(TaskError::PermissionDenied(_))
        ));
        assert!(matches!(
            f.store.cancel(&id, Principal::Panel(f.worker), Utc::now()),
            Err(TaskError::PermissionDenied(_))
        ));
        assert!(matches!(
            f.store
                .message(&id, Principal::Panel(stranger), msg("hi"), Utc::now()),
            Err(TaskError::PermissionDenied(_))
        ));
        assert_eq!(f.state(&id), TaskState::Submitted);
        f.store
            .message(&id, Principal::User, msg("from the user"), Utc::now())
            .unwrap();
        f.store.cancel(&id, Principal::User, Utc::now()).unwrap();
        assert_eq!(f.state(&id), TaskState::Canceled);
    }

    /// An answer to `input required` resumes `working`; a follow-up on a
    /// working task keeps the state and emits only the message.
    #[test]
    fn a_reply_resumes_input_required_only() {
        let mut f = fixture();
        let id = f.create();
        f.report(&id, Report::InputRequired).unwrap();
        let d = f
            .store
            .message(&id, Principal::Panel(f.main), msg("answer"), Utc::now())
            .unwrap();
        assert_eq!(
            (d.before, d.after),
            (Some(TaskState::InputRequired), TaskState::Working)
        );
        assert_eq!(d.updates.len(), 2);
        let d = f
            .store
            .message(&id, Principal::Panel(f.main), msg("also"), Utc::now())
            .unwrap();
        assert_eq!(d.after, TaskState::Working);
        assert!(matches!(d.updates.as_slice(), [StreamResponse::Message(_)]));
        f.report(&id, Report::AuthRequired).unwrap();
        let d = f
            .store
            .message(&id, Principal::Panel(f.main), msg("ok?"), Utc::now())
            .unwrap();
        assert_eq!(
            d.after,
            TaskState::AuthRequired,
            "auth required waits for the assignee"
        );
    }

    /// Artifacts come before the status that announces the result, carry
    /// caucus-made ids, and stay on the task.
    #[test]
    fn report_with_artifacts_emits_them_before_the_status() {
        let mut f = fixture();
        let id = f.create();
        let d = f
            .store
            .report(
                &id,
                f.worker,
                Report::Completed,
                Some("done".into()),
                vec![NewArtifact {
                    name: Some("report.md".into()),
                    parts: vec![Part::text("# result")],
                }],
                Utc::now(),
            )
            .unwrap();
        assert!(matches!(d.updates[0], StreamResponse::ArtifactUpdate(_)));
        assert!(matches!(d.updates[1], StreamResponse::StatusUpdate(_)));
        let task = f.store.get(&id).unwrap().task;
        assert_eq!(
            task.artifacts.unwrap()[0].name.as_deref(),
            Some("report.md")
        );
        assert_eq!(task.status.message.unwrap().role, Role::Agent);
    }

    /// Bad input is refused before anything changes: an agent-role message,
    /// raw bytes, a mismatched context, self-delegation.
    #[test]
    fn invalid_input_is_refused() {
        let mut f = fixture();
        let mut agent = msg("x");
        agent.role = Role::Agent;
        assert!(matches!(
            f.store
                .create(f.worker, "worker", Principal::User, agent, Utc::now()),
            Err(TaskError::InvalidParams(_))
        ));
        let mut raw = msg("x");
        raw.parts = vec![Part {
            content: PartContent::Raw("AAEC".into()),
            filename: None,
            media_type: None,
            metadata: None,
        }];
        assert!(matches!(
            f.store
                .create(f.worker, "worker", Principal::User, raw, Utc::now()),
            Err(TaskError::ContentTypeNotSupported(_))
        ));
        assert!(matches!(
            f.store.create(
                f.worker,
                "worker",
                Principal::Panel(f.worker),
                msg("x"),
                Utc::now()
            ),
            Err(TaskError::SelfDelegation(_))
        ));
        let id = f.create();
        let mut other = msg("x");
        other.context_id = Some("someone-else".into());
        assert!(matches!(
            f.store.message(&id, Principal::User, other, Utc::now()),
            Err(TaskError::InvalidParams(_))
        ));
        assert!(f.store.get("not-a-uuid").is_none());
    }

    /// A failed write leaves the task as it was, and the caller is told.
    #[cfg(unix)]
    #[test]
    fn a_failed_write_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let mut f = fixture();
        let id = f.create();
        let before = f.store.get(&id).unwrap();
        let dir = f.store.dir.clone();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = f.report(&id, Report::Completed);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(result, Err(TaskError::Io(_))), "{result:?}");
        assert_eq!(f.store.get(&id).unwrap(), before);
    }

    /// A reopened store holds the same tasks, and answers the same
    /// transitions the same way: closed stays closed, open stays open.
    #[test]
    fn a_reopened_store_keeps_tasks_and_their_rules() {
        let mut f = fixture();
        let done = f.create();
        f.report(&done, Report::Completed).unwrap();
        let open = f.create();
        f.report(&open, Report::InputRequired).unwrap();
        f.store.mark_delivered(open.parse().unwrap(), 1).unwrap();
        let root = f.store.dir.parent().unwrap().to_path_buf();
        let mut again = TaskStore::open(&root).unwrap();
        assert_eq!(again.get(&done), f.store.get(&done));
        assert_eq!(again.get(&open), f.store.get(&open));
        assert!(matches!(
            again.report(
                &done,
                f.worker,
                Report::Working,
                None,
                Vec::new(),
                Utc::now()
            ),
            Err(TaskError::Terminal { .. })
        ));
        assert!(
            again.undelivered().is_empty(),
            "the delivered count survives"
        );
        let d = again
            .message(&open, Principal::Panel(f.main), msg("answer"), Utc::now())
            .unwrap();
        assert_eq!(d.after, TaskState::Working);
    }

    /// An assignee that comes back in a fresh conversation is owed its open
    /// tasks' instructions again; one that resumed its conversation is not.
    #[test]
    fn a_fresh_assignee_is_owed_its_instructions_again() {
        let mut f = fixture();
        let task = f.create();
        let tid: TaskId = task.parse().unwrap();
        f.store.mark_delivered(tid, 1).unwrap();
        f.store.mark_reminded(tid, 1).unwrap();
        let resumed = PanelId::new();
        f.store.rebind(f.worker, resumed, true);
        assert!(f.store.undelivered().is_empty(), "resumed: already seen");
        let fresh = PanelId::new();
        f.store.rebind(resumed, fresh, false);
        let owed = f.store.undelivered();
        assert_eq!(owed.len(), 1, "fresh: owed again");
        assert_eq!(owed[0].tenant, fresh);
        f.store.mark_delivered(tid, 1).unwrap();
        assert_eq!(f.store.owed_reminder(fresh), vec![tid], "its reminder too");
    }

    /// A resume undoes the rebinds no session record confirmed, a task made
    /// on the new id meanwhile included; it keeps one whose new id the record
    /// already names, and one a record write confirmed.
    #[test]
    fn unconfirmed_rebinds_are_undone_against_the_record() {
        let mut f = fixture();
        let moved = f.create();
        let (worker, main) = (PanelId::new(), PanelId::new());
        f.store.rebind(f.worker, worker, true);
        f.store.rebind(f.main, main, true);
        let made = f
            .store
            .create(
                worker,
                "worker",
                Principal::Panel(main),
                msg("later"),
                Utc::now(),
            )
            .unwrap()
            .task_id
            .to_string();

        let mut again = TaskStore::open(f._tmp.path()).unwrap();
        again.undo_unconfirmed_rebinds(|id| id == main);
        for task in [&moved, &made] {
            let info = again.get(task).unwrap();
            assert_eq!(info.tenant, f.worker, "record names the old id: {task}");
            assert_eq!(
                info.delegator,
                Principal::Panel(main),
                "record names it: {task}"
            );
        }

        again.rebind(f.worker, worker, true);
        again.confirm_rebinds();
        let mut last = TaskStore::open(f._tmp.path()).unwrap();
        last.undo_unconfirmed_rebinds(|_| false);
        assert_eq!(last.get(&moved).unwrap().tenant, worker, "confirmed: kept");
    }

    /// Rebinding moves assignee and delegator ids, open or closed, and the
    /// moved task answers to its new panel.
    #[test]
    fn rebind_moves_both_principals() {
        let mut f = fixture();
        let open = f.create();
        let closed = f.create();
        f.report(&closed, Report::Completed).unwrap();
        let (new_worker, new_main) = (PanelId::new(), PanelId::new());
        assert_eq!(f.store.rebind(f.worker, new_worker, true), 2);
        assert_eq!(f.store.rebind(f.main, new_main, true), 2);
        assert_eq!(f.store.get(&closed).unwrap().tenant, new_worker);
        assert_eq!(
            f.store.get(&open).unwrap().delegator,
            Principal::Panel(new_main)
        );
        assert!(matches!(
            f.store.report(
                &open,
                f.worker,
                Report::Working,
                None,
                Vec::new(),
                Utc::now()
            ),
            Err(TaskError::PermissionDenied(_))
        ));
        f.store
            .report(
                &open,
                new_worker,
                Report::Working,
                None,
                Vec::new(),
                Utc::now(),
            )
            .unwrap();
    }

    /// A panel gone for good fails the open tasks assigned to it, cancels
    /// the open ones it delegated, all by caucus, and owes no report: those
    /// it was owed are marked told. Closed tasks keep their state.
    #[test]
    fn closing_a_gone_panels_tasks() {
        let mut f = fixture();
        let open = f.create();
        let closed = f.create();
        f.report(&closed, Report::Completed).unwrap();
        let deltas = f.store.close_tasks_of(f.worker, "was killed", Utc::now());
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].by, Actor::Caucus);
        assert_eq!(f.state(&open), TaskState::Failed);
        assert_eq!(f.state(&closed), TaskState::Completed);

        let delegated = f.create();
        let settled = f.create();
        f.report(&settled, Report::Completed).unwrap();
        assert_eq!(
            f.store.owed_reports().len(),
            3,
            "failed, completed, completed"
        );
        let deltas = f.store.close_tasks_of(f.main, "was killed", Utc::now());
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].by, Actor::Caucus);
        assert_eq!(f.state(&delegated), TaskState::Canceled);
        assert_eq!(f.state(&settled), TaskState::Completed);
        assert!(f.store.owed_reports().is_empty(), "no one to tell");
    }

    /// Instructions are owed in order until marked; a reminder is owed once
    /// per instruction, only while submitted or working.
    #[test]
    fn delivery_and_reminder_bookkeeping() {
        let mut f = fixture();
        let id = f.create();
        let tid: TaskId = id.parse().unwrap();
        assert!(
            f.store.owed_reminder(f.worker).is_empty(),
            "nothing delivered yet"
        );
        let owed = f.store.undelivered();
        assert_eq!(owed.len(), 1);
        f.store.mark_delivered(tid, owed[0].upto).unwrap();
        assert_eq!(f.store.owed_reminder(f.worker), vec![tid]);
        f.store.mark_reminded(tid, owed[0].upto).unwrap();
        assert!(
            f.store.owed_reminder(f.worker).is_empty(),
            "once per instruction"
        );
        f.report(&id, Report::Working).unwrap();
        f.store
            .message(&id, Principal::Panel(f.main), msg("more"), Utc::now())
            .unwrap();
        assert!(
            f.store.owed_reminder(f.worker).is_empty(),
            "the new instruction is not delivered"
        );
        let owed = f.store.undelivered();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].upto, 2);
        let text = |n| f.store.instruction(tid, n).map(|m| m.render());
        assert_eq!(text(2).as_deref(), Some("more"), "the owed one, by number");
        assert!(text(1).is_some_and(|t| t != "more"), "the first");
        assert_eq!(text(0), None);
        assert_eq!(text(3), None);
        f.store.mark_delivered(tid, 2).unwrap();
        assert_eq!(f.store.owed_reminder(f.worker), vec![tid]);
        f.report(&id, Report::InputRequired).unwrap();
        assert!(
            f.store.owed_reminder(f.worker).is_empty(),
            "settled tasks are not reminded"
        );
    }

    /// `ListTasks` sorts newest first, pages by cursor with an empty final
    /// token, filters, and omits artifacts unless asked.
    #[test]
    fn list_sorts_filters_and_pages() {
        let mut f = fixture();
        let t0 = Utc::now();
        let mut ids = Vec::new();
        for i in 0..5 {
            let d = f
                .store
                .create(
                    f.worker,
                    "worker",
                    Principal::User,
                    msg("x"),
                    t0 + Duration::seconds(i),
                )
                .unwrap();
            ids.push(d.task_id.to_string());
        }
        f.store
            .report(
                &ids[0],
                f.worker,
                Report::Working,
                None,
                Vec::new(),
                t0 + Duration::seconds(10),
            )
            .unwrap();
        let req = |token: Option<String>| ListTasksRequest {
            page_size: Some(2),
            page_token: token,
            ..Default::default()
        };
        let (page, next, size, total) = f.store.list(None, &req(None)).unwrap();
        assert_eq!((size, total), (2, 5));
        assert_eq!(page[0].id, ids[0], "the most recently updated first");
        assert_eq!(page[1].id, ids[4]);
        assert!(page[0].artifacts.is_none());
        let (page2, next2, _, _) = f.store.list(None, &req(Some(next))).unwrap();
        assert_eq!(
            page2.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
            vec![ids[3].clone(), ids[2].clone()]
        );
        let (page3, next3, _, _) = f.store.list(None, &req(Some(next2))).unwrap();
        assert_eq!(page3.len(), 1);
        assert_eq!(next3, "");
        let working = ListTasksRequest {
            status: Some(TaskState::Working),
            include_artifacts: Some(true),
            ..Default::default()
        };
        let (only, _, _, total) = f.store.list(None, &working).unwrap();
        assert_eq!((only.len(), total), (1, 1));
        assert!(only[0].artifacts.is_some());
        let (none, _, _, _) = f
            .store
            .list(Some(PanelId::new()), &ListTasksRequest::default())
            .unwrap();
        assert!(none.is_empty());
        assert!(
            f.store
                .list(
                    None,
                    &ListTasksRequest {
                        page_size: Some(101),
                        ..Default::default()
                    }
                )
                .is_err()
        );
    }

    /// A task that settled on input or auth waits on its delegator, so it
    /// keeps neither side busy; a submitted or working one does.
    #[test]
    fn only_unsettled_tasks_keep_their_panels_busy() {
        let mut f = fixture();
        let id = f.create();
        assert!(f.store.has_running_assigned_to(f.worker));
        assert!(f.store.has_running_delegated_by(f.main));
        f.report(&id, Report::InputRequired).unwrap();
        assert!(!f.store.has_running_assigned_to(f.worker), "input-required");
        assert!(!f.store.has_running_delegated_by(f.main), "input-required");
        f.report(&id, Report::AuthRequired).unwrap();
        assert!(!f.store.has_running_delegated_by(f.main), "auth-required");
        f.report(&id, Report::Working).unwrap();
        assert!(f.store.has_running_assigned_to(f.worker));
        assert!(f.store.has_running_delegated_by(f.main));
    }

    /// Tasks created in one millisecond are sent in the order they were
    /// created, whatever their random ids, and keep it across a reopen.
    #[test]
    fn tasks_of_one_millisecond_keep_their_creation_order() {
        let mut f = fixture();
        let now = Utc::now();
        let created: Vec<TaskId> = (0..20)
            .map(|_| {
                f.store
                    .create(
                        f.worker,
                        "worker",
                        Principal::Panel(f.main),
                        msg("do it"),
                        now,
                    )
                    .unwrap()
                    .task_id
            })
            .collect();
        let order = |store: &TaskStore| -> Vec<TaskId> {
            store.undelivered().iter().map(|u| u.task_id).collect()
        };
        assert_eq!(order(&f.store), created);
        let running: Vec<TaskId> = f
            .store
            .running_delegated_by(Principal::Panel(f.main))
            .iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(running, created, "running, same status time");
        let mut again = TaskStore::open(f._tmp.path()).unwrap();
        assert_eq!(order(&again), created, "reopened");
        let next = again
            .create(
                f.worker,
                "worker",
                Principal::Panel(f.main),
                msg("later"),
                now,
            )
            .unwrap()
            .task_id;
        assert_eq!(order(&again).last(), Some(&next), "after every older one");
    }

    /// A cancel is owed to the delegator as a report only when someone else
    /// made it: the delegator's own cancel is not reported back to it.
    #[test]
    fn a_delegator_is_not_told_of_its_own_cancel() {
        let mut f = fixture();
        let own = f.create();
        f.store
            .cancel(&own, Principal::Panel(f.main), Utc::now())
            .unwrap();
        assert!(f.store.owed_reports().is_empty(), "its own cancel");
        let users = f.create();
        f.store.cancel(&users, Principal::User, Utc::now()).unwrap();
        let owed = f.store.owed_reports();
        assert_eq!(owed.len(), 1, "the user's cancel");
        assert_eq!(owed[0].task.to_string(), users);
    }

    /// A panel cannot be its own task's assignee, and the refusal writes
    /// nothing.
    #[test]
    fn a_panel_cannot_delegate_to_itself() {
        let mut f = fixture();
        let err = f
            .store
            .create(
                f.worker,
                "worker",
                Principal::Panel(f.worker),
                msg("me"),
                Utc::now(),
            )
            .unwrap_err();
        assert!(
            matches!(err, TaskError::SelfDelegation(p) if p == f.worker),
            "{err}"
        );
        assert_eq!(f.store.all().count(), 0);
        assert_eq!(std::fs::read_dir(&f.store.dir).unwrap().count(), 0);
    }

    /// A settled status is owed to the delegator until marked reported; a
    /// new settled status is owed again, and the mark survives a reopen.
    #[test]
    fn reports_are_owed_once_per_settled_status() {
        let mut f = fixture();
        let main = Principal::Panel(f.main);
        let id = f.create();
        let tid: TaskId = id.parse().unwrap();
        assert!(f.store.owed_reports().is_empty(), "submitted is not news");
        assert_eq!(f.store.running_delegated_by(main).len(), 1);
        f.report(&id, Report::InputRequired).unwrap();
        let owed = f.store.owed_reports();
        assert_eq!(owed.len(), 1);
        assert!(f.store.running_delegated_by(main).is_empty());
        f.store.mark_reported(tid, owed[0].seq).unwrap();
        assert!(f.store.owed_reports().is_empty());
        // Statuses set within one millisecond carry one timestamp; the mark
        // still tells them apart.
        let at = f.store.get(&id).unwrap().status_at;
        f.store.message(&id, main, msg("answer"), at).unwrap();
        f.store
            .report(&id, f.worker, Report::Completed, None, Vec::new(), at)
            .unwrap();
        f.store.mark_reported(tid, owed[0].seq).unwrap();
        let owed = f.store.owed_reports();
        assert_eq!(
            owed.len(),
            1,
            "a mark for an older status leaves the new one owed"
        );
        let newest = owed[0].seq;
        f.store.mark_reported(tid, newest).unwrap();
        f.store.mark_reported(tid, newest - 1).unwrap();
        assert!(
            f.store.owed_reports().is_empty(),
            "a late mark for an older status does not reopen the newer report"
        );
        let root = f.store.dir.parent().unwrap().to_path_buf();
        let again = TaskStore::open(&root).unwrap();
        assert!(again.owed_reports().is_empty(), "the mark is persisted");
    }
}
