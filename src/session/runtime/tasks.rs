//! The multiplexer's side of A2A tasks (`docs/design.md` §13): it holds the
//! [`TaskStore`](crate::a2a::store::TaskStore) and is the only publisher of
//! what the store changed (Invariant I-11).

use chrono::Utc;
use serde::Serialize;
use tokio::sync::oneshot;
use tracing::warn;

use super::Multiplexer;
use crate::a2a::model::{
    AgentCapabilities, AgentCard, AgentInterface, AgentSkill, BINDING_URI, ListTasksResponse,
    PROTOCOL_VERSION, SendMessageResponse, StreamResponse, Task,
};
use crate::a2a::store::{Delta, Principal, TaskError, TaskId};
use crate::mcp::protocol::{A2aCall, ControlResponse, ErrorCode};
use crate::session::id::PanelId;

/// A blocking `SendMessage` waiting for its task to settle.
pub(super) struct ParkedSend {
    task: TaskId,
    history_length: Option<i32>,
    reply: oneshot::Sender<ControlResponse>,
}

/// How an A2A call is answered.
enum A2aAnswer {
    Now(ControlResponse),
    /// When `task` next settles (a blocking `SendMessage`).
    WhenSettled {
        task: TaskId,
        history_length: Option<i32>,
    },
}

/// An A2A call refused, with its binding error code.
struct Refusal {
    code: ErrorCode,
    message: String,
}

impl Refusal {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<TaskError> for Refusal {
    fn from(err: TaskError) -> Self {
        let code = match &err {
            TaskError::NotFound(_) => ErrorCode::TaskNotFound,
            TaskError::NotCancelable { .. } => ErrorCode::TaskNotCancelable,
            TaskError::Terminal { .. } => ErrorCode::UnsupportedOperation,
            TaskError::PermissionDenied(_) => ErrorCode::PermissionDenied,
            TaskError::InvalidParams(_) => ErrorCode::InvalidRequest,
            TaskError::ContentTypeNotSupported(_) => ErrorCode::ContentTypeNotSupported,
            TaskError::Io(_) => ErrorCode::Failed,
        };
        Self::new(code, err.to_string())
    }
}

/// `response` as the reply's `{"type":"a2a","response":…}`.
fn a2a_response(response: impl Serialize) -> ControlResponse {
    match serde_json::to_value(response) {
        Ok(response) => ControlResponse::A2a { response },
        Err(err) => ControlResponse::error(format!("serialise A2A response: {err}")),
    }
}

impl Multiplexer {
    /// Publish one task change the store has written, and answer the
    /// blocking `SendMessage`s its settling releases. Every store mutation's
    /// [`Delta`] comes through here and nowhere else, so a subscriber sees
    /// each persisted change exactly once.
    pub(super) fn apply_task_delta(&mut self, delta: Delta) {
        self.events
            .publish_task(delta.tenant, delta.by, &delta.updates);
        if delta.after.is_settled() {
            let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.parked_sends)
                .into_iter()
                .partition(|p| p.task == delta.task_id);
            self.parked_sends = waiting
                .into_iter()
                .filter(|p| !p.reply.is_closed())
                .collect();
            for parked in ready {
                let response = self.send_message_response(parked.task, parked.history_length);
                let _ = parked.reply.send(response);
            }
        }
    }

    /// Execute an A2A call from the control socket, answering through
    /// `reply` now or, for a blocking `SendMessage`, when its task settles.
    pub(super) fn begin_a2a(
        &mut self,
        caller: Option<PanelId>,
        call: A2aCall,
        reply: oneshot::Sender<ControlResponse>,
    ) {
        match self.a2a(caller, call) {
            A2aAnswer::Now(response) => {
                let _ = reply.send(response);
            }
            A2aAnswer::WhenSettled {
                task,
                history_length,
            } => self.parked_sends.push(ParkedSend {
                task,
                history_length,
                reply,
            }),
        }
    }

    /// Execute an A2A call that is answered at once. A blocking
    /// `SendMessage` needs a reply channel to wait on and is refused before
    /// anything happens.
    pub(super) fn a2a_now(&mut self, caller: Option<PanelId>, call: A2aCall) -> ControlResponse {
        if let A2aCall::SendMessage {
            request,
            stream: false,
        } = &call
            && !request
                .configuration
                .as_ref()
                .is_some_and(|c| c.return_immediately)
        {
            return ControlResponse::error(
                "a blocking SendMessage is answered only through the control socket",
            );
        }
        match self.a2a(caller, call) {
            A2aAnswer::Now(response) => response,
            A2aAnswer::WhenSettled { .. } => unreachable!("refused above"),
        }
    }

    fn a2a(&mut self, caller: Option<PanelId>, call: A2aCall) -> A2aAnswer {
        let principal = match caller {
            None => Ok(Principal::User),
            Some(id) if self.panels.iter().any(|p| p.id == id) => Ok(Principal::Panel(id)),
            Some(id) => Err(Refusal::new(
                ErrorCode::InvalidRequest,
                format!("caller {id} is not a panel of this session"),
            )),
        };
        match principal.and_then(|principal| self.run_a2a(principal, call)) {
            Ok(answer) => answer,
            Err(Refusal { code, message }) => {
                A2aAnswer::Now(ControlResponse::Fault { code, message })
            }
        }
    }

    fn run_a2a(&mut self, by: Principal, call: A2aCall) -> Result<A2aAnswer, Refusal> {
        use A2aAnswer::Now;
        let now = Utc::now();
        match call {
            A2aCall::SendMessage { request, stream } => {
                let request = *request;
                let config = request.configuration.unwrap_or_default();
                let delta = match request.message.task_id.clone() {
                    None => {
                        let tenant = self.live_tenant(request.tenant.as_deref())?;
                        self.tasks.create(tenant, by, request.message, now)?
                    }
                    Some(task) => {
                        self.check_tenant(&task, request.tenant.as_deref())?;
                        self.tasks.message(&task, by, request.message, now)?
                    }
                };
                let (task, settled) = (delta.task_id, delta.after.is_settled());
                self.apply_task_delta(delta);
                if stream {
                    let first = StreamResponse::Task(Box::new(
                        self.task_copy(task)
                            .with_history_length(config.history_length),
                    ));
                    return Ok(Now(self.task_stream(task, first)));
                }
                if config.return_immediately || settled {
                    return Ok(Now(self.send_message_response(task, config.history_length)));
                }
                Ok(A2aAnswer::WhenSettled {
                    task,
                    history_length: config.history_length,
                })
            }
            A2aCall::GetTask(request) => {
                let info = self.check_tenant(&request.id, request.tenant.as_deref())?;
                Ok(Now(a2a_response(
                    info.task.with_history_length(request.history_length),
                )))
            }
            A2aCall::ListTasks(request) => {
                let tenant = parse_tenant(request.tenant.as_deref())?;
                let (tasks, next_page_token, page_size, total_size) =
                    self.tasks.list(tenant, &request)?;
                Ok(Now(a2a_response(ListTasksResponse {
                    tasks,
                    next_page_token,
                    page_size,
                    total_size,
                })))
            }
            A2aCall::CancelTask(request) => {
                self.check_tenant(&request.id, request.tenant.as_deref())?;
                let delta = self.tasks.cancel(&request.id, by, now)?;
                let task = delta.task_id;
                self.apply_task_delta(delta);
                Ok(Now(a2a_response(self.task_copy(task))))
            }
            A2aCall::SubscribeToTask(request) => {
                let info = self.check_tenant(&request.id, request.tenant.as_deref())?;
                if info.state.is_terminal() {
                    return Err(Refusal::new(
                        ErrorCode::UnsupportedOperation,
                        format!(
                            "task {} is {}; there is nothing more to stream — read it with GetTask",
                            info.id,
                            info.state.words()
                        ),
                    ));
                }
                Ok(Now(self.task_stream(
                    info.id,
                    StreamResponse::Task(Box::new(info.task)),
                )))
            }
            A2aCall::GetAgentCard { tenant } => {
                let panel = self.live_tenant(Some(&tenant))?;
                Ok(Now(a2a_response(self.agent_card(panel))))
            }
            A2aCall::TaskUpdate {
                task,
                report,
                text,
                artifacts,
            } => {
                let Principal::Panel(panel) = by else {
                    return Err(Refusal::new(
                        ErrorCode::PermissionDenied,
                        "task_update is the assignee's report: pass its panel id as `caller`",
                    ));
                };
                let delta = self
                    .tasks
                    .report(&task, panel, report, text, artifacts, now)?;
                let task = delta.task_id;
                self.apply_task_delta(delta);
                Ok(Now(a2a_response(self.task_copy(task))))
            }
        }
    }

    /// The A2A copy of `task`, which the caller knows exists.
    fn task_copy(&self, task: TaskId) -> Task {
        self.tasks
            .get(&task.to_string())
            .map(|info| info.task)
            .expect("a task the store just answered for")
    }

    fn send_message_response(&self, task: TaskId, history_length: Option<i32>) -> ControlResponse {
        a2a_response(SendMessageResponse {
            task: self.task_copy(task).with_history_length(history_length),
        })
    }

    /// Answer a streaming call with `first`, then the task's changes after
    /// the feed's current `seq`.
    fn task_stream(&self, task: TaskId, first: StreamResponse) -> ControlResponse {
        match serde_json::to_value(first) {
            Ok(first) => ControlResponse::TaskStream {
                after: self.events.seq(),
                task: task.to_string(),
                first,
            },
            Err(err) => ControlResponse::error(format!("serialise A2A response: {err}")),
        }
    }

    /// The live panel `tenant` names: a new task's assignee, a card's panel.
    fn live_tenant(&self, tenant: Option<&str>) -> Result<PanelId, Refusal> {
        let panel = parse_tenant(tenant)?.ok_or_else(|| {
            Refusal::new(
                ErrorCode::InvalidRequest,
                "`tenant` is required: the id of the panel to address",
            )
        })?;
        if self.panels.iter().any(|p| p.id == panel) {
            Ok(panel)
        } else {
            Err(Refusal::new(
                ErrorCode::InvalidRequest,
                format!("tenant {panel} is not a panel of this session"),
            ))
        }
    }

    /// The task `id`, which must be assigned to `tenant` when one is named:
    /// a task under another tenant is not found under this one.
    fn check_tenant(
        &self,
        id: &str,
        tenant: Option<&str>,
    ) -> Result<crate::a2a::store::TaskInfo, Refusal> {
        let tenant = parse_tenant(tenant)?;
        self.tasks
            .get(id)
            .filter(|info| tenant.is_none_or(|t| t == info.tenant))
            .ok_or_else(|| Refusal::new(ErrorCode::TaskNotFound, format!("no such task: {id}")))
    }

    /// Panel `panel`'s agent card (`docs/design.md` §13.5).
    fn agent_card(&self, panel: PanelId) -> AgentCard {
        let role = self
            .panels
            .iter()
            .find(|p| p.id == panel)
            .map(|p| p.role.clone())
            .unwrap_or_default();
        let name = self
            .manifests
            .get(&panel)
            .map(|m| m.agent_name.clone())
            .unwrap_or_else(|| role.clone());
        let spec = self.config.roles.get(&role).ok();
        let about = spec.map(|s| s.description.clone()).unwrap_or_default();
        let skills = match spec.map(|s| s.skills.clone()) {
            Some(skills) if !skills.is_empty() => skills,
            _ => vec![AgentSkill {
                id: role.clone(),
                name: role.clone(),
                description: about.clone(),
                tags: vec![role.clone()],
                examples: Vec::new(),
            }],
        };
        AgentCard {
            name,
            description: if about.is_empty() {
                role
            } else {
                format!("{role}: {about}")
            },
            supported_interfaces: vec![AgentInterface {
                url: format!("unix://{}", self.control_sock_path.display()),
                protocol_binding: BINDING_URI.to_string(),
                tenant: Some(panel.to_string()),
                protocol_version: PROTOCOL_VERSION.to_string(),
            }],
            version: crate::VERSION.to_string(),
            capabilities: AgentCapabilities {
                streaming: true,
                push_notifications: false,
                extended_agent_card: false,
            },
            default_input_modes: vec!["text/plain".into(), "application/json".into()],
            default_output_modes: vec!["text/plain".into()],
            skills,
        }
    }

    /// Move the tasks of a panel that came back under a new id (a restart, a
    /// resume) to `new`. `old` is `None` for a record written before panels
    /// carried their id.
    pub(crate) fn rebind_tasks(&mut self, old: Option<PanelId>, new: PanelId) {
        if let Some(old) = old.filter(|old| *old != new) {
            self.tasks.rebind(old, new);
        }
    }

    /// Fail the open tasks assigned to `panel`, which is gone for good
    /// (killed, or not brought back): their delegators must not wait for it.
    pub(crate) fn fail_tasks_of(&mut self, panel: PanelId, why: &str) {
        let deltas = self.tasks.fail_assigned_to(panel, why, Utc::now());
        if !deltas.is_empty() {
            warn!(%panel, tasks = deltas.len(), %why, "failed the open tasks of a panel");
        }
        for delta in deltas {
            self.apply_task_delta(delta);
        }
    }
}

/// A `tenant` field as a panel id; absent or empty is none.
fn parse_tenant(tenant: Option<&str>) -> Result<Option<PanelId>, Refusal> {
    match tenant.filter(|t| !t.is_empty()) {
        None => Ok(None),
        Some(raw) => raw.parse().map(Some).map_err(|e| {
            Refusal::new(
                ErrorCode::InvalidRequest,
                format!("invalid tenant panel id `{raw}`: {e}"),
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2a::model::{Message, Part, Role, StreamResponse, TaskState};
    use crate::a2a::store::{Actor, Principal};
    use crate::bench_support::cat_panel;
    use crate::mcp::events::PanelEvent;
    use crate::session::runtime::test_support::*;
    use tempfile::TempDir;
    use tokio::sync::broadcast;

    fn delegate(mux: &mut Multiplexer, tenant: PanelId) -> String {
        let message = Message {
            message_id: "m-1".into(),
            context_id: None,
            task_id: None,
            role: Role::User,
            parts: vec![Part::text("do it")],
            metadata: None,
            extensions: Vec::new(),
            reference_task_ids: Vec::new(),
        };
        let delta = mux
            .tasks
            .create(tenant, Principal::User, message, Utc::now())
            .unwrap();
        let id = delta.task_id.to_string();
        mux.apply_task_delta(delta);
        id
    }

    fn task_events(rx: &mut broadcast::Receiver<PanelEvent>) -> Vec<(Actor, StreamResponse)> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                PanelEvent::Task { by, update, .. } => Some((by, *update)),
                _ => None,
            })
            .collect()
    }

    /// A new task reaches a `subscribe_events` subscriber as one `task`
    /// item, attributed to its delegator and addressed to its assignee.
    #[tokio::test]
    async fn a_task_change_is_published_on_the_event_feed() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let tenant = panel.id;
        mux.panels.push(panel);
        let mut rx = mux.events.subscriber().subscribe();
        let id = delegate(&mut mux, tenant);
        let events: Vec<PanelEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            matches!(events.as_slice(), [PanelEvent::Task { tenant: t, by: Actor::User, update, .. }]
                if *t == tenant && matches!(&**update, StreamResponse::Task(task) if task.id == id)),
            "{events:?}"
        );
        mux.shutdown();
    }

    /// Killing the assignee fails its open task, by caucus, and the failure
    /// is published.
    #[tokio::test]
    async fn killing_the_assignee_fails_its_open_tasks() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let tenant = panel.id;
        mux.panels.push(panel);
        let id = delegate(&mut mux, tenant);
        let mut rx = mux.events.subscriber().subscribe();
        mux.kill_panel(tenant).unwrap();
        assert_eq!(mux.tasks.get(&id).unwrap().state, TaskState::Failed);
        let events = task_events(&mut rx);
        assert!(
            matches!(events.as_slice(), [(Actor::Caucus, StreamResponse::StatusUpdate(u))]
                if u.status.state == TaskState::Failed),
            "{events:?}"
        );
        mux.shutdown();
    }

    /// Shutting the session down leaves open tasks open: `caucus resume`
    /// brings them back.
    #[tokio::test]
    async fn shutdown_keeps_open_tasks_open() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let tenant = panel.id;
        mux.panels.push(panel);
        let id = delegate(&mut mux, tenant);
        let root = mux.session.root_dir.clone();
        mux.shutdown();
        let reopened = crate::a2a::store::TaskStore::open(&root).unwrap();
        assert_eq!(reopened.get(&id).unwrap().state, TaskState::Submitted);
    }

    /// The session record keeps each panel's id, which resume moves the
    /// panel's tasks from.
    #[tokio::test]
    async fn the_session_record_keeps_panel_ids() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let id = panel.id;
        mux.panels.push(panel);
        let record = mux.build_record();
        assert_eq!(record.panels[0].panel_id, Some(id));
        mux.shutdown();
    }

    /// A panel back under a new id answers for its tasks; the old id no
    /// longer does.
    #[tokio::test]
    async fn rebind_moves_tasks_to_the_new_id() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let old = panel.id;
        mux.panels.push(panel);
        let id = delegate(&mut mux, old);
        let new = PanelId::new();
        mux.rebind_tasks(Some(old), new);
        assert_eq!(mux.tasks.get(&id).unwrap().tenant, new);
        mux.rebind_tasks(None, PanelId::new());
        assert_eq!(
            mux.tasks.get(&id).unwrap().tenant,
            new,
            "no old id, no move"
        );
        mux.shutdown();
    }

    /// `restart_panel` moves the panel's tasks to the replacement. Spawning
    /// needs a real agent CLI; the test is skipped when none is on PATH.
    #[tokio::test]
    async fn restart_panel_moves_tasks_to_the_replacement() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let Ok(old) = mux.spawn_panel("reviewer", None, None, None) else {
            eprintln!("skipping: no agent CLI on PATH");
            return;
        };
        let id = delegate(&mut mux, old);
        let new = mux.restart_panel(old).unwrap();
        let task = mux.tasks.get(&id).unwrap();
        assert_eq!(task.tenant, new);
        assert_eq!(
            task.state,
            TaskState::Submitted,
            "a restart does not fail it"
        );
        mux.shutdown();
    }

    mod binding {
        use super::*;
        use crate::a2a::model::{
            CancelTaskRequest, GetTaskRequest, ListTasksRequest, PartContent,
            SendMessageConfiguration, SendMessageRequest, SubscribeToTaskRequest,
        };
        use crate::a2a::store::{NewArtifact, Report};
        use crate::mcp::protocol::{A2aCall, ControlResponse, ErrorCode};
        use serde_json::Value;
        use tokio::sync::oneshot;

        struct Panels {
            _tmp: TempDir,
            mux: Multiplexer,
            main: PanelId,
            worker: PanelId,
        }

        fn panels() -> Panels {
            let tmp = TempDir::new().unwrap();
            let mut mux = mux(&tmp);
            let (main, worker) = (cat_panel("main"), cat_panel("worker"));
            let ids = (main.id, worker.id);
            mux.panels.push(main);
            mux.panels.push(worker);
            Panels {
                _tmp: tmp,
                mux,
                main: ids.0,
                worker: ids.1,
            }
        }

        fn message(text: &str, task: Option<&str>) -> Message {
            Message {
                message_id: uuid::Uuid::new_v4().to_string(),
                context_id: None,
                task_id: task.map(str::to_string),
                role: Role::User,
                parts: vec![Part::text(text)],
                metadata: None,
                extensions: Vec::new(),
                reference_task_ids: Vec::new(),
            }
        }

        fn send(tenant: Option<PanelId>, message: Message, immediately: bool) -> A2aCall {
            A2aCall::SendMessage {
                request: Box::new(SendMessageRequest {
                    tenant: tenant.map(|t| t.to_string()),
                    message,
                    configuration: Some(SendMessageConfiguration {
                        return_immediately: immediately,
                        ..Default::default()
                    }),
                    metadata: None,
                }),
                stream: false,
            }
        }

        fn update(task: &str, report: Report) -> A2aCall {
            A2aCall::TaskUpdate {
                task: task.into(),
                report,
                text: Some(format!("{report:?}")),
                artifacts: Vec::new(),
            }
        }

        impl Panels {
            fn call(
                &mut self,
                caller: Option<PanelId>,
                call: A2aCall,
            ) -> oneshot::Receiver<ControlResponse> {
                let (tx, rx) = oneshot::channel();
                self.mux.begin_a2a(caller, call, tx);
                rx
            }

            fn now(&mut self, caller: Option<PanelId>, call: A2aCall) -> ControlResponse {
                self.call(caller, call)
                    .try_recv()
                    .expect("answered at once")
            }

            /// Main delegates to the worker without waiting; the task id.
            fn delegate(&mut self) -> String {
                let main = self.main;
                let worker = Some(self.worker);
                task_of(self.now(Some(main), send(worker, message("do it", None), true))).id
            }
        }

        /// The task in an A2A answer: a `SendMessageResponse`'s or a bare
        /// `Task`.
        fn task_of(response: ControlResponse) -> Task {
            let ControlResponse::A2a { response } = response else {
                panic!("expected an A2A answer, got {response:?}");
            };
            let task = response.get("task").cloned().unwrap_or(response);
            serde_json::from_value(task).unwrap()
        }

        fn code(response: ControlResponse) -> ErrorCode {
            match response {
                ControlResponse::Fault { code, .. } => code,
                other => panic!("expected a fault, got {other:?}"),
            }
        }

        /// `returnImmediately` answers with the submitted task at once.
        #[tokio::test]
        async fn return_immediately_answers_with_the_submitted_task() {
            let mut p = panels();
            let id = p.delegate();
            let info = p.mux.tasks.get(&id).unwrap();
            assert_eq!(info.state, TaskState::Submitted);
            assert_eq!(info.delegator, Principal::Panel(p.main));
            assert_eq!(info.tenant, p.worker);
            p.mux.shutdown();
        }

        /// A blocking `SendMessage` is answered when its task settles —
        /// input required, then (after the reply) completed with its
        /// artifact — and not on a progress report.
        #[tokio::test]
        async fn a_blocking_send_is_answered_when_the_task_settles() {
            let mut p = panels();
            let (main, worker) = (p.main, p.worker);
            let mut rx = p.call(
                Some(main),
                send(Some(worker), message("do it", None), false),
            );
            assert!(rx.try_recv().is_err(), "parked");
            let id = p.mux.tasks.all().next().unwrap().task.id;
            p.now(Some(worker), update(&id, Report::Working));
            assert!(rx.try_recv().is_err(), "working is not settled");
            p.now(Some(worker), update(&id, Report::InputRequired));
            let task = task_of(rx.try_recv().unwrap());
            assert_eq!(task.status.state, TaskState::InputRequired);

            let mut rx = p.call(Some(main), send(None, message("yes", Some(&id)), false));
            assert!(rx.try_recv().is_err(), "the reply resumed working");
            p.now(
                Some(worker),
                A2aCall::TaskUpdate {
                    task: id.clone(),
                    report: Report::Completed,
                    text: Some("done".into()),
                    artifacts: vec![NewArtifact {
                        name: Some("report.md".into()),
                        parts: vec![Part::text("# result")],
                    }],
                },
            );
            let task = task_of(rx.try_recv().unwrap());
            assert_eq!(task.status.state, TaskState::Completed);
            assert_eq!(
                task.artifacts.unwrap()[0].name.as_deref(),
                Some("report.md")
            );
            p.mux.shutdown();
        }

        /// Only the assignee reports, only the delegator or the user
        /// cancels, and a caller must be a live panel.
        #[tokio::test]
        async fn callers_are_checked() {
            let mut p = panels();
            let (main, worker) = (p.main, p.worker);
            let id = p.delegate();
            assert_eq!(
                code(p.now(Some(main), update(&id, Report::Completed))),
                ErrorCode::PermissionDenied
            );
            assert_eq!(
                code(p.now(None, update(&id, Report::Completed))),
                ErrorCode::PermissionDenied
            );
            let cancel = |id: &str| {
                A2aCall::CancelTask(CancelTaskRequest {
                    tenant: None,
                    id: id.into(),
                    metadata: None,
                })
            };
            assert_eq!(
                code(p.now(Some(worker), cancel(&id))),
                ErrorCode::PermissionDenied
            );
            assert_eq!(
                code(p.now(Some(PanelId::new()), cancel(&id))),
                ErrorCode::InvalidRequest
            );
            let task = task_of(p.now(Some(main), cancel(&id)));
            assert_eq!(task.status.state, TaskState::Canceled);
            assert_eq!(code(p.now(None, cancel(&id))), ErrorCode::TaskNotCancelable);
            assert_eq!(
                code(p.now(Some(main), send(None, message("more", Some(&id)), true))),
                ErrorCode::UnsupportedOperation
            );
            p.mux.shutdown();
        }

        /// `tenant` addresses a live panel for a new task and scopes a
        /// lookup; raw bytes are refused as an unsupported content type.
        #[tokio::test]
        async fn tenants_address_and_scope_tasks() {
            let mut p = panels();
            let (main, worker) = (p.main, p.worker);
            let id = p.delegate();
            let get = |tenant: PanelId| {
                A2aCall::GetTask(GetTaskRequest {
                    tenant: Some(tenant.to_string()),
                    id: id.clone(),
                    history_length: Some(0),
                })
            };
            assert_eq!(code(p.now(None, get(main))), ErrorCode::TaskNotFound);
            let task = task_of(p.now(None, get(worker)));
            assert!(task.history.is_none(), "historyLength 0 leaves history out");
            assert_eq!(
                code(p.now(None, send(Some(PanelId::new()), message("x", None), true))),
                ErrorCode::InvalidRequest
            );
            assert_eq!(
                code(p.now(None, send(None, message("x", None), true))),
                ErrorCode::InvalidRequest
            );
            let mut raw = message("x", None);
            raw.parts[0].content = PartContent::Raw("AAEC".into());
            assert_eq!(
                code(p.now(None, send(Some(worker), raw, true))),
                ErrorCode::ContentTypeNotSupported
            );
            let list = A2aCall::ListTasks(Box::new(ListTasksRequest {
                tenant: Some(worker.to_string()),
                ..Default::default()
            }));
            let ControlResponse::A2a { response } = p.now(None, list) else {
                panic!("expected a list");
            };
            assert_eq!(response["totalSize"], 1);
            assert_eq!(response["nextPageToken"], "");
            assert!(response["tasks"][0].get("artifacts").is_none());
            p.mux.shutdown();
        }

        /// Subscribing answers with the task and the feed position to
        /// stream from; a terminal task has nothing to stream.
        #[tokio::test]
        async fn subscribe_answers_with_the_task_or_refuses_a_terminal_one() {
            let mut p = panels();
            let worker = p.worker;
            let id = p.delegate();
            let subscribe = |id: &str| {
                A2aCall::SubscribeToTask(SubscribeToTaskRequest {
                    tenant: None,
                    id: id.into(),
                })
            };
            match p.now(None, subscribe(&id)) {
                ControlResponse::TaskStream { after, task, first } => {
                    assert_eq!(after, p.mux.events.seq());
                    assert_eq!(task, id);
                    assert_eq!(first["task"]["id"], Value::from(id.clone()));
                }
                other => panic!("expected a stream, got {other:?}"),
            }
            p.now(Some(worker), update(&id, Report::Completed));
            assert_eq!(
                code(p.now(None, subscribe(&id))),
                ErrorCode::UnsupportedOperation
            );
            p.mux.shutdown();
        }

        /// A panel's card names the control socket and binding, with the
        /// panel as tenant, and a role skill when the role declares none.
        #[tokio::test]
        async fn agent_card_names_the_binding_and_the_role() {
            let mut p = panels();
            let worker = p.worker;
            let ControlResponse::A2a { response } = p.now(
                None,
                A2aCall::GetAgentCard {
                    tenant: worker.to_string(),
                },
            ) else {
                panic!("expected a card");
            };
            let card: AgentCard = serde_json::from_value(response).unwrap();
            let iface = &card.supported_interfaces[0];
            assert_eq!(iface.protocol_binding, BINDING_URI);
            assert_eq!(iface.tenant.as_deref(), Some(worker.to_string().as_str()));
            assert!(iface.url.starts_with("unix://") && iface.url.ends_with("-ctl.sock"));
            assert!(card.capabilities.streaming && !card.capabilities.push_notifications);
            assert_eq!(card.skills[0].id, "worker");
            assert!(card.description.starts_with("worker"));
            p.mux.shutdown();
        }
    }
}
