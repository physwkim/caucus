//! Control-socket wire protocol (`docs/design.md` §0 #4, §9).
//!
//! The main `caucus` process opens a *control socket* — a unix-domain socket
//! distinct from the turn-signal socket. Its clients are `caucus mcp-serve`
//! (the main worker's MCP server), `caucus ctl`, and any script that speaks
//! the framing below; the main process executes each call against the live
//! [`crate::session::Multiplexer`].
//!
//! Newline-delimited JSON, one call per connection:
//!
//! - call ([`ControlCall`]): `{"id": "<string>", "method": "<tool>",
//!   "params": {...}}`. `method` is an MCP tool name and `params` that tool's
//!   arguments, so every client shares one schema; [`ControlRequest::from_call`]
//!   decodes them.
//! - reply ([`ControlReply`]): `{"id": ..., "result": {"type": ..., ...}}` or
//!   `{"id": ..., "error": {"code": ..., "message": ...}}`.
//!
//! `subscribe_events` and `subscribe_lane_events` keep the connection open:
//! the result is followed by one [`ControlEvent`] line per panel event
//! ([`super::events`]) or per persisted lane event
//! ([`crate::agent::lane_bus`]) until the client closes the connection or
//! falls behind, which ends the stream with an [`ErrorCode::EventsLost`]
//! error.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::a2a::model::{
    CancelTaskRequest, GetTaskRequest, ListTasksRequest, Message, PROTOCOL_VERSION,
    SendMessageConfiguration, SendMessageRequest, SubscribeToTaskRequest, TaskState,
};
use crate::a2a::store::{AssigneeReport, ReportParams};
use crate::config::hosts::LOCAL_HOST;
use crate::role::spec::AgentCli;
use crate::session::id::{PanelId, SessionId};

use super::events::PanelEvent;
use super::{HostSummary, PanelSummary, ReadPanelMode};

/// Main-supplied hints for auto-answering a watched worker's selection menu
/// without disturbing the main worker. Attached to a worker's watch via
/// [`ControlRequest::QueueTasks`] and consulted by
/// [`crate::session::Multiplexer::poll_round_blocked_panels`] when a watched
/// panel stops mid-turn on an `AskUserQuestion`-style chooser.
///
/// An option *qualifies* when its label contains (ASCII-case-insensitively) at
/// least one `prefer` keyword (an empty `prefer` passes every option) **and**
/// none of the `avoid` keywords. caucus auto-selects an option **only when
/// exactly one qualifies** — zero or several qualifying options fall back to
/// the existing "ask the main worker" notice. This keeps the narrowed
/// invariant *"caucus never auto-answers a prompt the main worker did not
/// pre-authorize"*: the main worker pre-authorizes by naming the keywords, and
/// caucus acts only when they single out one option.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionPolicy {
    /// Keywords that *select* an option (case-insensitive substring of its
    /// label). Empty means "every option passes the positive test", so `avoid`
    /// alone decides — useful for "pick whatever, just not these".
    #[serde(default)]
    pub prefer: Vec<String>,
    /// Keywords that *veto* an option (case-insensitive substring of its
    /// label). An option whose label matches any of these never qualifies.
    #[serde(default)]
    pub avoid: Vec<String>,
}

/// One control-socket call as it travels on the wire.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlCall {
    /// Caller-chosen id, echoed on the reply.
    pub id: String,
    /// An MCP tool name (`list_panels`, `send_keys`, …).
    pub method: String,
    /// That tool's arguments; absent or `null` reads as none.
    #[serde(default)]
    pub params: Value,
    /// The panel making the call; absent is the user. Read by the A2A
    /// methods, `task_update` and `broadcast` (`docs/design.md` §13.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// A2A service parameters (`A2A-Version`), keys case-insensitive.
    #[serde(
        default,
        rename = "serviceParams",
        skip_serializing_if = "Option::is_none"
    )]
    pub service_params: Option<serde_json::Map<String, Value>>,
}

impl ControlCall {
    /// A call with no caller and no service parameters.
    pub fn new(id: impl Into<String>, method: impl Into<String>, params: Value) -> Self {
        Self {
            id: id.into(),
            method: method.into(),
            params,
            caller: None,
            service_params: None,
        }
    }
}

/// Why a call line did not decode: the error code to answer with and a
/// human-readable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallError {
    pub code: ErrorCode,
    pub message: String,
}

impl CallError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// One A2A call (`docs/design.md` §13.4), decoded with its A2A request
/// message.
#[derive(Debug, Clone, PartialEq)]
pub enum A2aCall {
    /// `SendMessage`, or `SendStreamingMessage` when `stream`.
    SendMessage {
        request: Box<SendMessageRequest>,
        stream: bool,
    },
    GetTask(GetTaskRequest),
    ListTasks(Box<ListTasksRequest>),
    CancelTask(CancelTaskRequest),
    SubscribeToTask(SubscribeToTaskRequest),
    /// The binding's discovery call: the card of panel `tenant`.
    GetAgentCard {
        tenant: String,
    },
    /// `task_update` — the assignee's report (not an A2A method).
    TaskUpdate(AssigneeReport),
}

/// What a conditional `send_keys` requires of its panel: checked when its
/// text is written, in the one transition that writes panel input
/// (`lane::step`), so nothing can change the panel between the check and the
/// write. Its Enter follows its text whatever the panel does meanwhile; the
/// send is answered when it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendCondition {
    /// The panel's `list_panels` state must be one of these; `None` accepts
    /// any. Never empty.
    pub states: Option<Vec<String>>,
    /// The panel's role must be this; `None` accepts any.
    pub role: Option<String>,
}

/// Where `spawn_role` runs a new panel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Placement {
    /// The `hosts.toml` sub-host; `None` is this machine.
    pub host: Option<String>,
    /// In a fresh git worktree of that machine's checkout instead of the
    /// checkout itself.
    pub worktree: bool,
}

/// What `spawn_role` asks for, past where the panel runs. `role` is a
/// free-form label — a known preset name (`worker`, `reviewer`, …) reuses that
/// preset's tool allowlist and permission mode, any other name is an ad-hoc
/// role built on the generic `worker` defaults. `model` / `agent_cli` are main
/// worker overrides; `prompt` is an inline system prompt that, when set, *is*
/// the role's instructions (replacing the preset's prompt template) — the
/// mechanism by which the main worker invents a role on the fly. `label` is
/// the caller's opaque name for the panel: kept with it across every relaunch
/// and shown in its rows and events, it changes nothing about the role.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RoleAsk {
    pub role: String,
    pub model: Option<String>,
    pub agent_cli: Option<AgentCli>,
    pub prompt: Option<String>,
    pub label: Option<String>,
}

impl RoleAsk {
    /// `role` with nothing else asked.
    pub fn role(role: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            ..Self::default()
        }
    }
}

/// One decoded control call ([`ControlRequest::from_call`]), executed by
/// [`crate::session::Multiplexer::execute_control`].
#[derive(Debug, Clone, PartialEq)]
pub enum ControlRequest {
    /// Type `text` into a panel's PTY; append a newline when `enter`. With a
    /// `condition` (`if_state` / `if_role`) nothing is written while the panel
    /// does not meet it, and the reply waits until the whole input, Enter
    /// included, is written or refused. Without `watch` (`watch: false`) the
    /// turn it opens arms no watch, so main hears nothing of it; a watch the
    /// panel already has stays.
    SendKeys {
        panel: PanelId,
        text: String,
        enter: bool,
        condition: Option<SendCondition>,
        watch: bool,
    },
    /// Send a single raw key to a panel's PTY — the escape hatch for keys
    /// `SendKeys` text cannot express (`esc`, arrows, `ctrl-*`, `tab`, function
    /// keys). `key` is a human-readable key name decoded by
    /// [`crate::input::parse_key_name`]. Unlike `SendKeys` with `enter`, this
    /// does no turn/`Working` bookkeeping — it is a bare keystroke.
    SendKey { panel: PanelId, key: String },
    /// Type the same `text` into several panels' PTYs at once — a round's
    /// fan-out, made by `caller` (`None`: the user). Answered at once with
    /// [`ControlResponse::Broadcast`], each panel's send as it stands then; a
    /// send that fails later is told to `caller`.
    Broadcast {
        panels: Vec<PanelId>,
        text: String,
        enter: bool,
        caller: Option<PanelId>,
    },
    /// Send `Ctrl-C` (0x03) to a panel's PTY.
    CtrlC { panel: PanelId },
    /// Read a panel's captured output in `mode`.
    ReadPanel { panel: PanelId, mode: ReadPanelMode },
    /// Spawn a new panel for `ask` at `placement`.
    SpawnRole { ask: RoleAsk, placement: Placement },
    /// Kill a panel; its worktree (if any) is enqueued for cleanup.
    KillPanel { panel: PanelId },
    /// Restart a sub-agent panel in place: tear it down and respawn a fresh
    /// agent resuming the same conversation in the same worktree. Answered with
    /// the NEW panel id ([`ControlResponse::Spawned`]). The main worker panel
    /// cannot be restarted.
    RestartPanel { panel: PanelId },
    /// List every live panel with role + derived state.
    ListPanels,
    /// List this machine and the sub-hosts with status and load.
    ListHosts,
    /// Queue follow-up tasks on one worker, and set how caucus watches it.
    ///
    /// caucus already watches every panel it hands a prompt to, so this is not
    /// how a worker becomes visible — it is how the main worker keeps one busy
    /// across several tasks and tunes the watch. `tasks` is an ordered queue:
    /// the panel is fed its next task each time it goes idle (so an early
    /// finisher keeps working instead of reporting a half-done assignment), and
    /// it settles — i.e. its result is delivered — only once it is idle *and*
    /// the queue is empty. An empty `tasks` sets the options alone.
    ///
    /// `read_mode` selects what the worker's result is read as, captured the
    /// instant it settles (default `last_message`). `fallback_secs` is the
    /// safety net: a worker still mid-turn whose screen has not changed for
    /// that long is reported as possibly stuck (no result yet, its last note,
    /// the tasks still queued), once per silence, and stays watched with its
    /// queue intact. `selection_hints` lets caucus auto-answer that
    /// worker's selection menus without interrupting the main worker — see
    /// [`SelectionPolicy`]; absent (default `None`) escalates every menu.
    ///
    /// Answered with a [`ControlResponse::Panel`] describing the resulting
    /// watch, or an error if the panel is unknown or is the main panel.
    QueueTasks {
        panel: PanelId,
        tasks: Vec<String>,
        read_mode: Option<ReadPanelMode>,
        fallback_secs: Option<u64>,
        selection_hints: Option<SelectionPolicy>,
    },
    /// Collect every watched worker that is ready right now. This is the
    /// **pull** half of delivery.
    ///
    /// Each worker that has settled is answered with its own report and its
    /// watch is spent; one whose stall alarm is due is answered with an
    /// interim notice and stays watched; the workers still running are
    /// reported as a status line instead — settled vs working vs draining
    /// backlog, the backlog remaining, and the seconds of screen silence left
    /// before a stall alarm — and stay watched. There is no barrier: the early
    /// finishers come back while the slow ones are still working. Each status is
    /// read from the settle latch, so a worker that finished and was later
    /// re-woken still reads `settled`.
    ///
    /// Both halves exist because the push
    /// (`crate::session::runtime::Multiplexer::poll_worker_watches`) types the
    /// report into the main panel and so can only fire while that panel is
    /// *idle* — i.e. after the main worker ends its turn. A main worker that
    /// stays in its turn polling is `Working` throughout, so the push can never
    /// land: main waits for its workers and the workers wait for main to stop
    /// waiting. The stall alarm does not break that livelock — it makes a
    /// worker *due*, not *deliverable*. Handing the report to the poller does.
    ///
    /// Answered with a [`ControlResponse::Panel`] (text). A worker is delivered
    /// exactly once across both halves, because delivering it removes its watch.
    CollectWorkers,
    /// Stop watching one worker: caucus drops its watch, stops feeding it any
    /// queued backlog, and never delivers its result. The panel keeps running —
    /// only the watch is dropped, and a later prompt re-arms one.
    /// Answered with [`ControlResponse::Ok`], or an error if it is not watched.
    StopWatching { panel: PanelId },
    /// Read the interactive selection menu shown in a panel (if any) as
    /// readable text. Answered with a [`ControlResponse::Panel`].
    ReadMenu { panel: PanelId },
    /// Pick option `index` (the displayed 1-based number) in a panel's
    /// selection menu: caucus navigates the chooser there and presses Enter.
    SelectOption { panel: PanelId, index: usize },
    /// Hold the reply until `panel` stops working: its `list_panels` state
    /// leaves `working` / `spawning`. `timeout_secs` defaults to
    /// [`DEFAULT_WAIT_SECS`] and may not exceed [`MAX_WAIT_SECS`]. Answered
    /// with the panel's summary ([`ControlResponse::Panels`]), or an error on
    /// timeout, for an unknown or vanished panel, or for the main panel.
    Wait {
        panel: PanelId,
        timeout_secs: Option<u64>,
    },
    /// Open a [`super::events`] subscription. Answered with
    /// [`ControlResponse::Subscribed`], the snapshot the events that follow
    /// apply to. Not an MCP tool: only the control socket can stream.
    SubscribeEvents,
    /// An A2A call, or `task_update`, from `caller` (`None`: the user).
    /// Answered with [`ControlResponse::A2a`], or for a streaming call
    /// [`ControlResponse::TaskStream`].
    A2a {
        caller: Option<PanelId>,
        call: A2aCall,
    },
    /// One of main's task tools (`delegate`, `task_reply`, `task_cancel`,
    /// `task_get`, `task_list`): the A2A call it stands for, run with the
    /// main panel as caller. Answered at once with [`ControlResponse::A2a`].
    MainTask(A2aCall),
    /// Open a lane-event subscription: answered with [`ControlResponse::Ok`],
    /// then one [`crate::agent::lane_bus::LaneEventRecord`] per lane event
    /// the session persists from then on. Nothing earlier is replayed; the
    /// manifests hold it. Not an MCP tool.
    SubscribeLaneEvents,
}

impl ControlRequest {
    /// Decode one call: `method` is an MCP tool name and `args` its
    /// arguments, `null` reading as none. `Err` carries a human-readable
    /// message naming the bad argument.
    pub fn from_call(method: &str, args: &Value) -> Result<Self, String> {
        Self::decode_tool(method, args)
    }

    /// Decode one call line: the A2A methods and `task_update` with the
    /// line's `caller` and `serviceParams`, every other method as
    /// [`Self::from_call`] does. The control socket decodes here and nowhere
    /// else.
    pub fn from_control_call(call: &ControlCall) -> Result<Self, CallError> {
        let invalid = |message: String| CallError::new(ErrorCode::InvalidRequest, message);
        let caller = || match call.caller.as_deref().filter(|c| !c.is_empty()) {
            None => Ok(None),
            Some(raw) => raw
                .parse::<PanelId>()
                .map(Some)
                .map_err(|e| invalid(format!("invalid caller panel id `{raw}`: {e}"))),
        };
        let Some(method) = A2aMethod::of(&call.method) else {
            let mut request = Self::decode_tool(&call.method, &call.params).map_err(invalid)?;
            if let Self::Broadcast { caller: by, .. } = &mut request {
                *by = caller()?;
            }
            return Ok(request);
        };
        let caller = caller()?;
        if method.needs_version() {
            check_version(call.service_params.as_ref())?;
        }
        let params = if call.params.is_null() {
            Value::Object(Default::default())
        } else {
            call.params.clone()
        };
        fn parse<T: serde::de::DeserializeOwned>(
            method: &str,
            params: Value,
        ) -> Result<T, CallError> {
            serde_json::from_value(params).map_err(|e| {
                CallError::new(
                    ErrorCode::InvalidRequest,
                    format!("invalid {method} params: {e}"),
                )
            })
        }
        let name = call.method.as_str();
        let call = match method {
            A2aMethod::SendMessage | A2aMethod::SendStreamingMessage => {
                let request: SendMessageRequest = parse(name, params)?;
                if request
                    .configuration
                    .as_ref()
                    .is_some_and(|c| c.task_push_notification_config.is_some())
                {
                    return Err(CallError::new(
                        ErrorCode::PushNotificationNotSupported,
                        "caucus does not send push notifications; subscribe instead",
                    ));
                }
                A2aCall::SendMessage {
                    request: Box::new(request),
                    stream: method == A2aMethod::SendStreamingMessage,
                }
            }
            A2aMethod::GetTask => A2aCall::GetTask(parse(name, params)?),
            A2aMethod::ListTasks => A2aCall::ListTasks(Box::new(parse(name, params)?)),
            A2aMethod::CancelTask => A2aCall::CancelTask(parse(name, params)?),
            A2aMethod::SubscribeToTask => A2aCall::SubscribeToTask(parse(name, params)?),
            A2aMethod::GetAgentCard => {
                #[derive(Deserialize)]
                struct P {
                    tenant: String,
                }
                A2aCall::GetAgentCard {
                    tenant: parse::<P>(name, params)?.tenant,
                }
            }
            A2aMethod::GetExtendedAgentCard => {
                return Err(CallError::new(
                    ErrorCode::UnsupportedOperation,
                    "caucus agent cards have no extended form (extendedAgentCard: false)",
                ));
            }
            A2aMethod::PushConfig => {
                return Err(CallError::new(
                    ErrorCode::PushNotificationNotSupported,
                    "caucus does not send push notifications (pushNotifications: false)",
                ));
            }
            A2aMethod::TaskUpdate => {
                let params: ReportParams = parse(name, params)?;
                A2aCall::TaskUpdate(params.decode().map_err(invalid)?)
            }
        };
        Ok(Self::A2a { caller, call })
    }

    /// Whether the call streams a task's changes after its reply.
    pub fn streams_task(&self) -> bool {
        matches!(
            self,
            Self::A2a {
                call: A2aCall::SendMessage { stream: true, .. } | A2aCall::SubscribeToTask(_),
                ..
            }
        )
    }

    fn decode_tool(method: &str, args: &Value) -> Result<Self, String> {
        /// Pull a required string argument.
        fn string(args: &Value, name: &str) -> Result<String, String> {
            args.get(name)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("missing string argument `{name}`"))
        }
        /// Main's sends return the task at once, without its history: the
        /// result comes back as a report when the task settles.
        fn at_once() -> SendMessageConfiguration {
            SendMessageConfiguration {
                return_immediately: true,
                history_length: Some(0),
                ..Default::default()
            }
        }
        /// Pull a required panel-id argument and parse it.
        fn panel(args: &Value) -> Result<PanelId, String> {
            let raw = args
                .get("panel")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string argument `panel`".to_string())?;
            raw.parse::<PanelId>()
                .map_err(|e| format!("invalid panel id `{raw}`: {e}"))
        }

        if !(args.is_null() || args.is_object()) {
            return Err("`params` must be an object".to_string());
        }

        match method {
            "send_keys" => {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument `text`".to_string())?
                    .to_string();
                let enter = args.get("enter").and_then(Value::as_bool).unwrap_or(false);
                let states = match args.get("if_state") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let states = v
                            .as_array()
                            .filter(|a| !a.is_empty())
                            .and_then(|a| {
                                a.iter()
                                    .map(|s| s.as_str().map(str::to_owned))
                                    .collect::<Option<Vec<_>>>()
                            })
                            .ok_or_else(|| {
                                "`if_state` must be a non-empty array of state names".to_string()
                            })?;
                        Some(states)
                    }
                };
                let role = match args.get("if_role") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_str()
                            .ok_or_else(|| "`if_role` must be a string".to_string())?
                            .to_owned(),
                    ),
                };
                let condition =
                    (states.is_some() || role.is_some()).then_some(SendCondition { states, role });
                let watch = match args.get("watch") {
                    None | Some(Value::Null) => true,
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| "`watch` must be a boolean".to_string())?,
                };
                Ok(Self::SendKeys {
                    panel: panel(args)?,
                    text,
                    enter,
                    condition,
                    watch,
                })
            }
            "send_key" => {
                let key = args
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument `key`".to_string())?
                    .to_string();
                Ok(Self::SendKey {
                    panel: panel(args)?,
                    key,
                })
            }
            "broadcast" => {
                let raw = args
                    .get("panels")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "missing array argument `panels`".to_string())?;
                let panels = raw
                    .iter()
                    .map(|v| {
                        let s = v.as_str().ok_or_else(|| {
                            "`panels` entries must be panel-id strings".to_string()
                        })?;
                        s.parse::<PanelId>()
                            .map_err(|e| format!("invalid panel id `{s}`: {e}"))
                    })
                    .collect::<Result<Vec<PanelId>, String>>()?;
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument `text`".to_string())?
                    .to_string();
                let enter = args.get("enter").and_then(Value::as_bool).unwrap_or(false);
                Ok(Self::Broadcast {
                    panels,
                    text,
                    enter,
                    caller: None,
                })
            }
            "ctrl_c" => Ok(Self::CtrlC {
                panel: panel(args)?,
            }),
            "read_panel" => {
                let mode_raw = args
                    .get("mode")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument `mode`".to_string())?;
                // `turn` carries its index in a sibling integer arg rather than in
                // the mode string, so the mode stays a plain enum value.
                let mode = if mode_raw == "turn" {
                    let n = args.get("turn").and_then(Value::as_u64).ok_or_else(|| {
                        "mode `turn` requires a non-negative integer argument `turn`".to_string()
                    })? as usize;
                    ReadPanelMode::Turn(n)
                } else {
                    serde_json::from_value(json!(mode_raw)).map_err(|_| {
                        format!(
                            "invalid mode `{mode_raw}` \
                             (expected screen|scrollback|since_last_turn|last_message|turn)"
                        )
                    })?
                };
                Ok(Self::ReadPanel {
                    panel: panel(args)?,
                    mode,
                })
            }
            "spawn_role" => {
                let role = args
                    .get("role")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string argument `role`".to_string())?
                    .to_string();
                let worktree = args
                    .get("worktree")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let host = args
                    .get("host")
                    .and_then(Value::as_str)
                    .filter(|&h| h != LOCAL_HOST)
                    .map(str::to_string);
                let placement = Placement { host, worktree };
                let model = args
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let agent_cli = match args.get("agent_cli").and_then(Value::as_str) {
                    Some(raw) => Some(
                        serde_json::from_value::<AgentCli>(json!(raw))
                            .map_err(|_| format!("invalid agent_cli `{raw}`"))?,
                    ),
                    None => None,
                };
                let prompt = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let label = args
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Ok(Self::SpawnRole {
                    ask: RoleAsk {
                        role,
                        model,
                        agent_cli,
                        prompt,
                        label,
                    },
                    placement,
                })
            }
            "kill_panel" => Ok(Self::KillPanel {
                panel: panel(args)?,
            }),
            "restart_panel" => Ok(Self::RestartPanel {
                panel: panel(args)?,
            }),
            "list_panels" => Ok(Self::ListPanels),
            "list_hosts" => Ok(Self::ListHosts),
            "queue_tasks" => {
                let tasks = match args.get("tasks") {
                    Some(v) => {
                        let arr = v.as_array().ok_or_else(|| {
                            "`tasks` must be an array of task strings".to_string()
                        })?;
                        arr.iter()
                            .map(|t| {
                                t.as_str()
                                    .map(str::to_string)
                                    .ok_or_else(|| "`tasks` entries must be strings".to_string())
                            })
                            .collect::<Result<Vec<String>, String>>()?
                    }
                    None => Vec::new(),
                };
                let read_mode = match args.get("read_mode").and_then(Value::as_str) {
                    Some(raw) => Some(serde_json::from_value(json!(raw)).map_err(|_| {
                        format!(
                            "invalid read_mode `{raw}` \
                             (expected screen|scrollback|since_last_turn|last_message)"
                        )
                    })?),
                    None => None,
                };
                let fallback_secs = match args.get("fallback_secs") {
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        "`fallback_secs` must be a non-negative integer".to_string()
                    })?),
                    None => None,
                };
                let selection_hints = match args.get("selection_hints") {
                    Some(v) => Some(
                        serde_json::from_value::<SelectionPolicy>(v.clone()).map_err(|e| {
                            format!(
                                "`selection_hints` must be an object with optional \
                                     `prefer` / `avoid` string arrays: {e}"
                            )
                        })?,
                    ),
                    None => None,
                };
                Ok(Self::QueueTasks {
                    panel: panel(args)?,
                    tasks,
                    read_mode,
                    fallback_secs,
                    selection_hints,
                })
            }
            "collect_workers" => Ok(Self::CollectWorkers),
            "stop_watching" => Ok(Self::StopWatching {
                panel: panel(args)?,
            }),
            "read_menu" => Ok(Self::ReadMenu {
                panel: panel(args)?,
            }),
            "select_option" => {
                let index = args
                    .get("index")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "missing integer argument `index`".to_string())?
                    as usize;
                Ok(Self::SelectOption {
                    panel: panel(args)?,
                    index,
                })
            }
            "wait" => {
                let timeout_secs = match args.get("timeout_secs") {
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        "`timeout_secs` must be a non-negative integer".to_string()
                    })?),
                    None => None,
                };
                Ok(Self::Wait {
                    panel: panel(args)?,
                    timeout_secs,
                })
            }
            "delegate" => Ok(Self::MainTask(A2aCall::SendMessage {
                request: Box::new(SendMessageRequest {
                    tenant: Some(panel(args)?.to_string()),
                    message: Message::user_text(string(args, "text")?, None),
                    configuration: Some(at_once()),
                    metadata: None,
                }),
                stream: false,
            })),
            "task_reply" => Ok(Self::MainTask(A2aCall::SendMessage {
                request: Box::new(SendMessageRequest {
                    tenant: None,
                    message: Message::user_text(string(args, "text")?, Some(string(args, "task")?)),
                    configuration: Some(at_once()),
                    metadata: None,
                }),
                stream: false,
            })),
            "task_cancel" => Ok(Self::MainTask(A2aCall::CancelTask(CancelTaskRequest {
                tenant: None,
                id: string(args, "task")?,
                metadata: None,
            }))),
            "task_get" => Ok(Self::MainTask(A2aCall::GetTask(GetTaskRequest {
                tenant: None,
                id: string(args, "task")?,
                history_length: None,
            }))),
            "task_list" => {
                let status = match args.get("state").and_then(Value::as_str) {
                    None => None,
                    Some(name) => Some(
                        TaskState::from_name(name)
                            .ok_or_else(|| format!("unknown task state `{name}`"))?,
                    ),
                };
                let tenant = match args.get("panel") {
                    None | Some(Value::Null) => None,
                    Some(_) => Some(panel(args)?.to_string()),
                };
                Ok(Self::MainTask(A2aCall::ListTasks(Box::new(
                    ListTasksRequest {
                        tenant,
                        status,
                        history_length: Some(0),
                        include_artifacts: Some(false),
                        ..Default::default()
                    },
                ))))
            }
            "subscribe_events" => Ok(Self::SubscribeEvents),
            "subscribe_lane_events" => Ok(Self::SubscribeLaneEvents),
            other => Err(format!("unknown method `{other}`")),
        }
    }
}

/// The call methods [`ControlRequest::from_control_call`] decodes as A2A.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum A2aMethod {
    SendMessage,
    SendStreamingMessage,
    GetTask,
    ListTasks,
    CancelTask,
    SubscribeToTask,
    GetAgentCard,
    GetExtendedAgentCard,
    /// Any of the four push-notification config methods.
    PushConfig,
    TaskUpdate,
}

impl A2aMethod {
    fn of(method: &str) -> Option<Self> {
        Some(match method {
            "SendMessage" => Self::SendMessage,
            "SendStreamingMessage" => Self::SendStreamingMessage,
            "GetTask" => Self::GetTask,
            "ListTasks" => Self::ListTasks,
            "CancelTask" => Self::CancelTask,
            "SubscribeToTask" => Self::SubscribeToTask,
            "GetAgentCard" => Self::GetAgentCard,
            "GetExtendedAgentCard" => Self::GetExtendedAgentCard,
            "CreateTaskPushNotificationConfig"
            | "GetTaskPushNotificationConfig"
            | "ListTaskPushNotificationConfigs"
            | "DeleteTaskPushNotificationConfig" => Self::PushConfig,
            "task_update" => Self::TaskUpdate,
            _ => return None,
        })
    }

    /// A2A methods carry `A2A-Version` (§3.6). `task_update` is caucus's own
    /// and `GetAgentCard` is how a client learns the version, so neither
    /// does.
    fn needs_version(self) -> bool {
        !matches!(self, Self::TaskUpdate | Self::GetAgentCard)
    }
}

/// Require `A2A-Version: 1.0` among `params`, the key read case-insensitively.
/// An absent or empty version means 0.3 (§3.6.2), which this binding does not
/// speak.
fn check_version(params: Option<&serde_json::Map<String, Value>>) -> Result<(), CallError> {
    let version = params
        .into_iter()
        .flatten()
        .find(|(k, _)| k.eq_ignore_ascii_case("A2A-Version"))
        .and_then(|(_, v)| v.as_str())
        .unwrap_or("");
    if version == PROTOCOL_VERSION {
        return Ok(());
    }
    let seen = if version.is_empty() {
        "no A2A-Version (read as 0.3)".to_string()
    } else {
        format!("A2A-Version {version}")
    };
    Err(CallError::new(
        ErrorCode::VersionNotSupported,
        format!(
            "{seen}: this binding speaks A2A {PROTOCOL_VERSION}; send serviceParams {{\"A2A-Version\":\"{PROTOCOL_VERSION}\"}}"
        ),
    ))
}

/// [`ControlRequest::Wait`]'s timeout when the caller names none.
pub const DEFAULT_WAIT_SECS: u64 = 600;

/// The longest [`ControlRequest::Wait`] caucus accepts. The MCP clients'
/// per-call timeouts are set above it (`crate::mcp::serve::TOOL_TIMEOUT_SECS`)
/// so the client never abandons a wait caucus is still holding.
pub const MAX_WAIT_SECS: u64 = 3600;

/// The multiplexer's answer to a [`ControlRequest`]. On the wire it travels
/// inside a [`ControlReply`]: a success as `result`, [`Self::Error`] as an
/// `error` with code [`ErrorCode::Failed`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlResponse {
    /// `send_keys` / `ctrl_c` / `kill_panel` succeeded — no payload.
    Ok,
    /// `read_panel` succeeded; `text` is the captured slice.
    Panel { text: String },
    /// `spawn_role` succeeded; `panel` is the new panel id.
    Spawned { panel: PanelId },
    /// `list_panels` succeeded.
    Panels { panels: Vec<PanelSummary> },
    /// `broadcast` was accepted: each panel's send as it stood then.
    Broadcast { sends: Vec<BroadcastSend> },
    /// `list_hosts` succeeded.
    Hosts { hosts: Vec<HostSummary> },
    /// `subscribe_events` succeeded: `panels` are the rows as of event `seq`;
    /// the stream continues at `seq + 1`. `session_id` is this session's, as
    /// lane events and the shims' `CAUCUS_SESSION_ID` name it.
    Subscribed {
        session_id: SessionId,
        seq: u64,
        panels: Vec<PanelSummary>,
    },
    /// An A2A call (or `task_update`) succeeded; `response` is the method's
    /// A2A response message (`docs/design.md` §13.4).
    A2a { response: Value },
    /// A streaming A2A call is answered: `first` (a `StreamResponse`) goes
    /// out as [`Self::A2a`], then every change to `task` published after
    /// event `after`. Never on the wire as such: the control server unpacks
    /// it.
    #[serde(skip)]
    TaskStream {
        after: u64,
        task: String,
        first: Value,
    },
    /// The call failed with a specific `code` (the A2A errors). Never a
    /// `result`: sent as an error.
    #[serde(skip)]
    Fault { code: ErrorCode, message: String },
    /// The tool call failed; `message` is human-readable. Never a `result`:
    /// [`ControlReply::response`] sends it as an error.
    #[serde(skip)]
    Error { message: String },
    /// A `send_keys` wrote its text and did not submit it: the user typed
    /// into the line before its Enter, which made the line theirs, or the
    /// chooser its text answered went. Never a `result`: sent as an
    /// [`ErrorCode::Failed`] error, like [`Self::Error`].
    #[serde(skip)]
    Unsubmitted { message: String },
    /// A conditional `send_keys` found its panel in `state` with `role`,
    /// outside its condition, and did not write. Never a `result`: sent as an
    /// [`ErrorCode::ConditionFailed`] error carrying both.
    #[serde(skip)]
    Refused {
        state: String,
        role: String,
        message: String,
    },
}

impl ControlResponse {
    /// Build an error response from any displayable error.
    pub fn error(message: impl std::fmt::Display) -> Self {
        Self::Error {
            message: message.to_string(),
        }
    }
}

/// Where one `broadcast` send stood when the broadcast was answered.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BroadcastSend {
    pub panel: PanelId,
    pub status: SendStatus,
    /// Why it was refused or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What became of a send when it was accepted.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SendStatus {
    /// Its text is in the panel; its Enter, if any, written or about to be.
    Written,
    /// Nothing of it is written yet: the agent has not started, or input
    /// sent before it is still being written.
    Queued,
    /// A gate refused it; nothing was written.
    Refused,
    /// Its panel is gone or could not be written to; nothing was written.
    Failed,
}

/// One control-socket reply line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlReply {
    /// The call's `id`; `None` when the line carried no string `id`.
    pub id: Option<String>,
    #[serde(flatten)]
    body: ReplyBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ReplyBody {
    Result(ControlResponse),
    Error(ReplyError),
}

/// The `error` member of a failed [`ControlReply`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReplyError {
    pub code: ErrorCode,
    pub message: String,
    /// For [`ErrorCode::ConditionFailed`]: the panel as it refused, as
    /// `state` and `role` beside `code`. Boxed: it is rare, and every reply
    /// carries the slot.
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Box<Refusal>>,
}

/// The panel a conditional `send_keys` found outside its condition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Refusal {
    pub state: String,
    pub role: String,
}

/// Why a call failed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line is not a valid call: not JSON, too long, no string `id`, an
    /// unknown `method`, or bad `params`. Nothing was executed.
    InvalidRequest,
    /// The multiplexer executed the call and it failed.
    Failed,
    /// The multiplexer is shutting down and did not answer.
    Unavailable,
    /// A `subscribe_events` subscriber fell more than
    /// [`super::events::EVENT_RING`] events behind (a `subscribe_lane_events`
    /// one, more than [`crate::agent::lane_bus::BUS_CAPACITY`]). The stream
    /// ends; subscribe again for a fresh snapshot (lane events: backfill from
    /// the manifests by `index`).
    EventsLost,
    /// A conditional `send_keys`'s panel was not in a required state or role
    /// when caucus came to write its text; the error carries both. Nothing
    /// was written.
    ConditionFailed,
    /// A2A `TaskNotFoundError`.
    TaskNotFound,
    /// A2A `TaskNotCancelableError`: the task is already terminal.
    TaskNotCancelable,
    /// A2A `PushNotificationNotSupportedError`.
    PushNotificationNotSupported,
    /// A2A `UnsupportedOperationError`: a message to or subscription on a
    /// terminal task, the extended agent card.
    UnsupportedOperation,
    /// A2A `ContentTypeNotSupportedError`: a `raw` part.
    ContentTypeNotSupported,
    /// A2A `VersionNotSupportedError`.
    VersionNotSupported,
    /// The caller may not do this to the task: a report from a panel that
    /// is not its assignee, a cancel or message from one that is not its
    /// delegator.
    PermissionDenied,
}

/// One streamed line: `{"id": ..., "event": ...}`, `id` being the
/// subscribing call's and `event` a [`PanelEvent`] (`subscribe_events`) or a
/// [`crate::agent::lane_bus::LaneEventRecord`] (`subscribe_lane_events`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlEvent<E = PanelEvent> {
    pub id: String,
    pub event: E,
}

impl ControlReply {
    /// The reply carrying the multiplexer's `response`; a
    /// [`ControlResponse::Error`] becomes a [`ErrorCode::Failed`] error.
    pub fn response(id: Option<String>, response: ControlResponse) -> Self {
        let body = match response {
            ControlResponse::Error { message } | ControlResponse::Unsubmitted { message } => {
                ReplyBody::Error(ReplyError {
                    code: ErrorCode::Failed,
                    message,
                    refusal: None,
                })
            }
            ControlResponse::Fault { code, message } => ReplyBody::Error(ReplyError {
                code,
                message,
                refusal: None,
            }),
            // Only the control server answers a stream, with its first item.
            ControlResponse::TaskStream { first, .. } => {
                ReplyBody::Result(ControlResponse::A2a { response: first })
            }
            ControlResponse::Refused {
                state,
                role,
                message,
            } => ReplyBody::Error(ReplyError {
                code: ErrorCode::ConditionFailed,
                message,
                refusal: Some(Box::new(Refusal { state, role })),
            }),
            response => ReplyBody::Result(response),
        };
        Self { id, body }
    }

    /// An error reply.
    pub fn error(id: Option<String>, code: ErrorCode, message: impl std::fmt::Display) -> Self {
        Self {
            id,
            body: ReplyBody::Error(ReplyError {
                code,
                message: message.to_string(),
                refusal: None,
            }),
        }
    }

    /// The result, or the error the server reported.
    pub fn into_result(self) -> Result<ControlResponse, ReplyError> {
        match self.body {
            ReplyBody::Result(response) => Ok(response),
            ReplyBody::Error(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_send_keys_request() {
        let id = PanelId::new();
        let req = ControlRequest::from_call(
            "send_keys",
            &json!({"panel": id.to_string(), "text": "/clear", "enter": true}),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::SendKeys {
                panel: id,
                text: "/clear".into(),
                enter: true,
                condition: None,
                watch: true,
            }
        );
    }

    #[test]
    fn send_keys_takes_an_optional_boolean_watch() {
        let id = PanelId::new().to_string();
        let watch_of = |args: Value| match ControlRequest::from_call("send_keys", &args) {
            Ok(ControlRequest::SendKeys { watch, .. }) => Ok(watch),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e),
        };
        let base = json!({"panel": id, "text": "/clear", "enter": true});
        assert_eq!(watch_of(base.clone()), Ok(true));
        for (watch, want) in [
            (json!(false), Ok(false)),
            (json!(true), Ok(true)),
            (Value::Null, Ok(true)),
        ] {
            let mut args = base.clone();
            args["watch"] = watch;
            assert_eq!(watch_of(args), want);
        }
        let mut args = base;
        args["watch"] = json!("false");
        assert_eq!(watch_of(args), Err("`watch` must be a boolean".to_string()));
    }

    #[test]
    fn build_send_key_request() {
        let id = PanelId::new();
        let req =
            ControlRequest::from_call("send_key", &json!({"panel": id.to_string(), "key": "esc"}))
                .unwrap();
        assert_eq!(
            req,
            ControlRequest::SendKey {
                panel: id,
                key: "esc".into(),
            }
        );
    }

    #[test]
    fn build_send_key_requires_key() {
        let id = PanelId::new();
        let err =
            ControlRequest::from_call("send_key", &json!({"panel": id.to_string()})).unwrap_err();
        assert!(err.contains("missing string argument `key`"));
    }

    #[test]
    fn build_broadcast_request_with_enter() {
        let a = PanelId::new();
        let b = PanelId::new();
        let req = ControlRequest::from_call(
            "broadcast",
            &json!({"panels": [a.to_string(), b.to_string()], "text": "the agenda", "enter": true}),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::Broadcast {
                panels: vec![a, b],
                text: "the agenda".into(),
                enter: true,
                caller: None,
            }
        );
    }

    /// A broadcast call line names its caller, as an A2A call does.
    #[test]
    fn a_broadcast_call_carries_its_caller() {
        let (a, main) = (PanelId::new(), PanelId::new());
        let mut call = ControlCall::new(
            "1",
            "broadcast",
            json!({"panels": [a.to_string()], "text": "go"}),
        );
        call.caller = Some(main.to_string());
        let req = ControlRequest::from_control_call(&call).unwrap();
        assert!(
            matches!(req, ControlRequest::Broadcast { caller, .. } if caller == Some(main)),
            "{req:?}"
        );
    }

    #[test]
    fn build_broadcast_request_defaults_enter() {
        let a = PanelId::new();
        let req = ControlRequest::from_call(
            "broadcast",
            &json!({"panels": [a.to_string()], "text": "hi"}),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::Broadcast {
                panels: vec![a],
                text: "hi".into(),
                enter: false,
                caller: None,
            }
        );
    }

    #[test]
    fn build_broadcast_requires_panels_array() {
        let err = ControlRequest::from_call("broadcast", &json!({"text": "hi"})).unwrap_err();
        assert!(err.contains("missing array argument `panels`"));
    }

    #[test]
    fn build_broadcast_requires_text() {
        let a = PanelId::new();
        let err = ControlRequest::from_call("broadcast", &json!({"panels": [a.to_string()]}))
            .unwrap_err();
        assert!(err.contains("missing string argument `text`"));
    }

    #[test]
    fn build_broadcast_rejects_bad_panel_id() {
        let err = ControlRequest::from_call(
            "broadcast",
            &json!({"panels": ["not-a-ulid"], "text": "hi"}),
        )
        .unwrap_err();
        assert!(err.contains("invalid panel id"));
    }

    #[test]
    fn build_read_panel_request() {
        let id = PanelId::new();
        let req = ControlRequest::from_call(
            "read_panel",
            &json!({"panel": id.to_string(), "mode": "since_last_turn"}),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::ReadPanel {
                panel: id,
                mode: ReadPanelMode::SinceLastTurn,
            }
        );
    }

    #[test]
    fn build_read_panel_turn_mode() {
        let id = PanelId::new();
        let req = ControlRequest::from_call(
            "read_panel",
            &json!({"panel": id.to_string(), "mode": "turn", "turn": 3}),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::ReadPanel {
                panel: id,
                mode: ReadPanelMode::Turn(3),
            }
        );
    }

    #[test]
    fn build_read_panel_turn_mode_requires_an_index() {
        let id = PanelId::new();
        let err = ControlRequest::from_call(
            "read_panel",
            &json!({"panel": id.to_string(), "mode": "turn"}),
        )
        .unwrap_err();
        assert!(err.contains("requires a non-negative integer argument `turn`"));
    }

    #[test]
    fn build_read_panel_rejects_bad_mode() {
        let id = PanelId::new();
        let err = ControlRequest::from_call(
            "read_panel",
            &json!({"panel": id.to_string(), "mode": "everything"}),
        )
        .unwrap_err();
        assert!(err.contains("invalid mode"));
    }

    #[test]
    fn build_spawn_role_request_with_overrides() {
        let req = ControlRequest::from_call(
            "spawn_role",
            &json!({"role": "backend", "worktree": true, "agent_cli": "codex"}),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::SpawnRole {
                ask: RoleAsk {
                    agent_cli: Some(AgentCli::Codex),
                    ..RoleAsk::role("backend")
                },
                placement: Placement {
                    host: None,
                    worktree: true,
                },
            }
        );
    }

    /// A free-form role: an arbitrary role name plus the inline `prompt`
    /// that becomes its system prompt, and the panel's own `label`, are
    /// decoded off the MCP tool args.
    #[test]
    fn build_spawn_role_request_with_inline_prompt() {
        let req = ControlRequest::from_call(
            "spawn_role",
            &json!({
                "role": "perf-profiler",
                "model": "opus",
                "agent_cli": "codex",
                "prompt": "You profile hot paths and report findings.",
                "label": "decoder"
            }),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::SpawnRole {
                ask: RoleAsk {
                    role: "perf-profiler".into(),
                    model: Some("opus".into()),
                    agent_cli: Some(AgentCli::Codex),
                    prompt: Some("You profile hot paths and report findings.".into()),
                    label: Some("decoder".into()),
                },
                placement: Placement::default(),
            }
        );
    }

    #[test]
    fn build_request_rejects_bad_panel_id() {
        let err = ControlRequest::from_call("ctrl_c", &json!({"panel": "not-a-ulid"})).unwrap_err();
        assert!(err.contains("invalid panel id"));
    }

    #[test]
    fn build_restart_panel_request() {
        let id = PanelId::new();
        let req =
            ControlRequest::from_call("restart_panel", &json!({"panel": id.to_string()})).unwrap();
        assert_eq!(req, ControlRequest::RestartPanel { panel: id });
    }

    #[test]
    fn build_subscribe_events_takes_no_args() {
        for params in [Value::Null, json!({})] {
            let req = ControlRequest::from_call("subscribe_events", &params).unwrap();
            assert_eq!(req, ControlRequest::SubscribeEvents);
        }
        let req = ControlRequest::from_call("subscribe_lane_events", &Value::Null).unwrap();
        assert_eq!(req, ControlRequest::SubscribeLaneEvents);
    }

    #[test]
    fn event_line_wire_shape() {
        let panel = PanelId::new();
        let line = ControlEvent {
            id: "s".into(),
            event: PanelEvent::PanelRemoved {
                seq: 4,
                panel_id: panel,
            },
        };
        assert_eq!(
            serde_json::to_value(&line).unwrap(),
            json!({"id": "s", "event": {"type": "panel_removed", "seq": 4, "panel_id": panel.to_string()}})
        );
        let lost = ControlReply::error(Some("s".into()), ErrorCode::EventsLost, "behind");
        assert_eq!(
            serde_json::to_value(&lost).unwrap(),
            json!({"id": "s", "error": {"code": "events_lost", "message": "behind"}})
        );
    }

    #[test]
    fn build_list_panels_takes_no_args() {
        let req = ControlRequest::from_call("list_panels", &json!({})).unwrap();
        assert_eq!(req, ControlRequest::ListPanels);
    }

    #[test]
    fn build_queue_tasks_request() {
        let a = PanelId::new();
        let req = ControlRequest::from_call(
            "queue_tasks",
            &json!({
                "panel": a.to_string(),
                "tasks": ["CA-SR-2", "CA-SR-3"],
                "read_mode": "since_last_turn",
                "fallback_secs": 90
            }),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::QueueTasks {
                panel: a,
                tasks: vec!["CA-SR-2".to_string(), "CA-SR-3".to_string()],
                read_mode: Some(ReadPanelMode::SinceLastTurn),
                fallback_secs: Some(90),
                selection_hints: None,
            }
        );
    }

    #[test]
    fn build_queue_tasks_parses_selection_hints() {
        let a = PanelId::new();
        let req = ControlRequest::from_call(
            "queue_tasks",
            &json!({
                "panel": a.to_string(),
                "selection_hints": {
                    "prefer": ["structural", "at source"],
                    "avoid": ["broad refactor"]
                }
            }),
        )
        .unwrap();
        assert_eq!(
            req,
            ControlRequest::QueueTasks {
                panel: a,
                tasks: vec![],
                read_mode: None,
                fallback_secs: None,
                selection_hints: Some(SelectionPolicy {
                    prefer: vec!["structural".to_string(), "at source".to_string()],
                    avoid: vec!["broad refactor".to_string()],
                }),
            }
        );
    }

    #[test]
    fn build_queue_tasks_rejects_bad_selection_hints() {
        let a = PanelId::new();
        // `prefer` must be an array of strings, not a bare string.
        let err = ControlRequest::from_call(
            "queue_tasks",
            &json!({"panel": a.to_string(), "selection_hints": {"prefer": "structural"}}),
        )
        .unwrap_err();
        assert!(err.contains("selection_hints"), "got: {err}");
    }

    /// `tasks` and every option default when omitted: a bare panel id is a valid
    /// call (it just re-arms/keeps the watch with caucus's defaults).
    #[test]
    fn build_queue_tasks_defaults_optional_fields() {
        let a = PanelId::new();
        let req =
            ControlRequest::from_call("queue_tasks", &json!({"panel": a.to_string()})).unwrap();
        assert_eq!(
            req,
            ControlRequest::QueueTasks {
                panel: a,
                tasks: vec![],
                read_mode: None,
                fallback_secs: None,
                selection_hints: None,
            }
        );
    }

    #[test]
    fn build_queue_tasks_requires_a_panel() {
        let err = ControlRequest::from_call("queue_tasks", &json!({})).unwrap_err();
        assert!(
            err.contains("missing string argument `panel`"),
            "got: {err}"
        );
    }

    #[test]
    fn build_queue_tasks_rejects_non_string_tasks() {
        let a = PanelId::new();
        let err = ControlRequest::from_call(
            "queue_tasks",
            &json!({"panel": a.to_string(), "tasks": "not-an-array"}),
        )
        .unwrap_err();
        assert!(
            err.contains("`tasks` must be an array of task strings"),
            "got: {err}"
        );
        let err = ControlRequest::from_call(
            "queue_tasks",
            &json!({"panel": a.to_string(), "tasks": [1, 2]}),
        )
        .unwrap_err();
        assert!(
            err.contains("`tasks` entries must be strings"),
            "got: {err}"
        );
    }

    #[test]
    fn build_collect_workers_takes_no_args() {
        let req = ControlRequest::from_call("collect_workers", &json!({})).unwrap();
        assert_eq!(req, ControlRequest::CollectWorkers);
    }

    #[test]
    fn build_stop_watching_request() {
        let a = PanelId::new();
        let req =
            ControlRequest::from_call("stop_watching", &json!({"panel": a.to_string()})).unwrap();
        assert_eq!(req, ControlRequest::StopWatching { panel: a });
    }

    #[test]
    fn build_stop_watching_rejects_bad_panel_id() {
        let err = ControlRequest::from_call("stop_watching", &json!({"panel": "not-a-ulid"}))
            .unwrap_err();
        assert!(err.contains("invalid panel id"), "got: {err}");
    }

    #[test]
    fn build_wait_request() {
        let a = PanelId::new();
        let req = ControlRequest::from_call("wait", &json!({"panel": a.to_string()})).unwrap();
        assert_eq!(
            req,
            ControlRequest::Wait {
                panel: a,
                timeout_secs: None,
            }
        );
        let req =
            ControlRequest::from_call("wait", &json!({"panel": a.to_string(), "timeout_secs": 45}))
                .unwrap();
        assert_eq!(
            req,
            ControlRequest::Wait {
                panel: a,
                timeout_secs: Some(45),
            }
        );
        let err =
            ControlRequest::from_call("wait", &json!({"panel": a.to_string(), "timeout_secs": -1}))
                .unwrap_err();
        assert!(err.contains("timeout_secs"), "got: {err}");
    }

    #[test]
    fn build_read_menu_request() {
        let a = PanelId::new();
        let req = ControlRequest::from_call("read_menu", &json!({"panel": a.to_string()})).unwrap();
        assert_eq!(req, ControlRequest::ReadMenu { panel: a });
    }

    #[test]
    fn build_select_option_request() {
        let a = PanelId::new();
        let req = ControlRequest::from_call(
            "select_option",
            &json!({"panel": a.to_string(), "index": 2}),
        )
        .unwrap();
        assert_eq!(req, ControlRequest::SelectOption { panel: a, index: 2 });
    }

    #[test]
    fn build_select_option_requires_index() {
        let a = PanelId::new();
        let err = ControlRequest::from_call("select_option", &json!({"panel": a.to_string()}))
            .unwrap_err();
        assert!(err.contains("missing integer argument `index`"));
    }

    #[test]
    fn build_spawn_role_defaults_are_optional() {
        let req = ControlRequest::from_call("spawn_role", &json!({"role": "backend"})).unwrap();
        assert_eq!(
            req,
            ControlRequest::SpawnRole {
                ask: RoleAsk::role("backend"),
                placement: Placement::default(),
            }
        );
    }

    #[test]
    fn spawn_role_host_places_the_panel_with_or_without_a_worktree() {
        let placement = |args| match ControlRequest::from_call("spawn_role", &args) {
            Ok(ControlRequest::SpawnRole { placement, .. }) => Ok(placement),
            Ok(other) => panic!("decoded {other:?}"),
            Err(err) => Err(err),
        };
        let on = |host: Option<&str>, worktree| {
            Ok(Placement {
                host: host.map(str::to_string),
                worktree,
            })
        };
        assert_eq!(
            placement(json!({"role": "w", "host": "build-1"})),
            on(Some("build-1"), false)
        );
        assert_eq!(
            placement(json!({"role": "w", "host": "build-1", "worktree": true})),
            on(Some("build-1"), true)
        );
        assert_eq!(
            placement(json!({"role": "w", "host": "local", "worktree": true})),
            on(None, true)
        );
    }

    #[test]
    fn from_call_reads_null_params_as_no_arguments() {
        assert_eq!(
            ControlRequest::from_call("list_panels", &Value::Null).unwrap(),
            ControlRequest::ListPanels
        );
        let err = ControlRequest::from_call("ctrl_c", &Value::Null).unwrap_err();
        assert!(
            err.contains("missing string argument `panel`"),
            "got: {err}"
        );
    }

    #[test]
    fn from_call_rejects_non_object_params() {
        let err = ControlRequest::from_call("list_panels", &json!(["x"])).unwrap_err();
        assert!(err.contains("`params` must be an object"), "got: {err}");
    }

    #[test]
    fn from_call_rejects_an_unknown_method() {
        let err = ControlRequest::from_call("drop_tables", &json!({})).unwrap_err();
        assert!(err.contains("unknown method `drop_tables`"), "got: {err}");
    }

    #[test]
    fn call_params_default_to_null() {
        let call: ControlCall =
            serde_json::from_str(r#"{"id":"1","method":"list_panels"}"#).unwrap();
        assert_eq!(call.params, Value::Null);
        assert!(serde_json::from_str::<ControlCall>(r#"{"method":"list_panels"}"#).is_err());
    }

    #[test]
    fn reply_wire_shape() {
        let ok = ControlReply::response(Some("7".into()), ControlResponse::Ok);
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"id": "7", "result": {"type": "ok"}})
        );
        let failed = ControlReply::response(Some("7".into()), ControlResponse::error("boom"));
        assert_eq!(
            serde_json::to_value(&failed).unwrap(),
            json!({"id": "7", "error": {"code": "failed", "message": "boom"}})
        );
        let invalid = ControlReply::error(None, ErrorCode::InvalidRequest, "not json");
        assert_eq!(
            serde_json::to_value(&invalid).unwrap(),
            json!({"id": null, "error": {"code": "invalid_request", "message": "not json"}})
        );
    }

    #[test]
    fn reply_round_trips_into_its_result() {
        for response in [
            ControlResponse::Ok,
            ControlResponse::Panel {
                text: "hello".into(),
            },
            ControlResponse::Spawned {
                panel: PanelId::new(),
            },
            ControlResponse::Panels { panels: vec![] },
            ControlResponse::Broadcast {
                sends: vec![
                    BroadcastSend {
                        panel: PanelId::new(),
                        status: SendStatus::Queued,
                        reason: None,
                    },
                    BroadcastSend {
                        panel: PanelId::new(),
                        status: SendStatus::Refused,
                        reason: Some("busy".into()),
                    },
                ],
            },
            ControlResponse::Subscribed {
                session_id: SessionId::new(),
                seq: 3,
                panels: vec![crate::mcp::events::test_row(PanelId::new(), "idle")],
            },
        ] {
            let line =
                serde_json::to_string(&ControlReply::response(Some("1".into()), response.clone()))
                    .unwrap();
            let back: ControlReply = serde_json::from_str(&line).unwrap();
            assert_eq!(back.into_result(), Ok(response));
        }
        let line = serde_json::to_string(&ControlReply::response(
            None,
            ControlResponse::error("no such panel"),
        ))
        .unwrap();
        let back: ControlReply = serde_json::from_str(&line).unwrap();
        assert_eq!(
            back.into_result(),
            Err(ReplyError {
                code: ErrorCode::Failed,
                message: "no such panel".into(),
                refusal: None,
            })
        );
    }

    /// `if_state` / `if_role` make a send conditional; either alone does, and
    /// an empty or non-string state list is refused before anything runs.
    #[test]
    fn send_keys_takes_an_optional_condition() {
        let id = PanelId::new();
        let call = |extra: Value| {
            let mut args = json!({"panel": id.to_string(), "text": "hi", "enter": true});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            ControlRequest::from_call("send_keys", &args)
        };
        let condition = |req: ControlRequest| match req {
            ControlRequest::SendKeys { condition, .. } => condition,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            condition(
                call(json!({"if_state": ["idle", "working"], "if_role": "bl-main"})).unwrap()
            ),
            Some(SendCondition {
                states: Some(vec!["idle".into(), "working".into()]),
                role: Some("bl-main".into()),
            })
        );
        assert_eq!(
            condition(call(json!({"if_role": "bl-main"})).unwrap()),
            Some(SendCondition {
                states: None,
                role: Some("bl-main".into()),
            })
        );
        assert_eq!(condition(call(json!({})).unwrap()), None);
        for bad in [
            json!({"if_state": []}),
            json!({"if_state": ["idle", 3]}),
            json!({"if_role": 1}),
        ] {
            assert!(call(bad.clone()).is_err(), "{bad}");
        }
    }

    /// A refusal travels as a `condition_failed` error naming the state and
    /// role the panel had.
    #[test]
    fn a_refusal_carries_the_panels_state_and_role() {
        let reply = ControlReply::response(
            Some("1".into()),
            ControlResponse::Refused {
                state: "awaiting_selection".into(),
                role: "bl-main".into(),
                message: "not idle".into(),
            },
        );
        let line = serde_json::to_value(&reply).unwrap();
        assert_eq!(
            line,
            json!({"id": "1", "error": {"code": "condition_failed", "message": "not idle",
                   "state": "awaiting_selection", "role": "bl-main"}})
        );
        let back: ControlReply = serde_json::from_value(line).unwrap();
        assert_eq!(
            back.into_result().unwrap_err().refusal,
            Some(Box::new(Refusal {
                state: "awaiting_selection".into(),
                role: "bl-main".into(),
            }))
        );
    }

    #[test]
    fn selection_policy_defaults_empty_keyword_lists() {
        // Either keyword list may be omitted; each defaults to an empty Vec.
        let policy: SelectionPolicy = serde_json::from_str(r#"{"prefer":["structural"]}"#).unwrap();
        assert_eq!(policy.prefer, vec!["structural".to_string()]);
        assert!(policy.avoid.is_empty());
        // And a full round-trip preserves both.
        let full = SelectionPolicy {
            prefer: vec!["structural".to_string(), "at source".to_string()],
            avoid: vec!["rewrite".to_string()],
        };
        let line = serde_json::to_string(&full).unwrap();
        assert_eq!(
            serde_json::from_str::<SelectionPolicy>(&line).unwrap(),
            full
        );
    }

    fn a2a_line(
        method: &str,
        caller: Option<&str>,
        version: Option<&str>,
        params: Value,
    ) -> ControlCall {
        ControlCall {
            caller: caller.map(str::to_string),
            service_params: version
                .map(|v| serde_json::Map::from_iter([("a2a-version".to_string(), Value::from(v))])),
            ..ControlCall::new("a", method, params)
        }
    }

    fn a2a_err(call: &ControlCall) -> ErrorCode {
        ControlRequest::from_control_call(call).unwrap_err().code
    }

    /// An A2A call decodes with its caller and request; the version key is
    /// read case-insensitively.
    #[test]
    fn send_message_decodes_with_caller() {
        let panel = PanelId::new();
        let call = a2a_line(
            "SendMessage",
            Some(&panel.to_string()),
            Some("1.0"),
            json!({"tenant": "t", "message": {"messageId": "m", "role": "ROLE_USER",
                   "parts": [{"text": "hi"}]}}),
        );
        match ControlRequest::from_control_call(&call).unwrap() {
            ControlRequest::A2a {
                caller,
                call: A2aCall::SendMessage { request, stream },
            } => {
                assert_eq!(caller, Some(panel));
                assert!(!stream);
                assert_eq!(request.tenant.as_deref(), Some("t"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// A2A methods need `A2A-Version: 1.0`; absent means 0.3. `task_update`
    /// and `GetAgentCard` need none.
    #[test]
    fn a2a_methods_need_version_one() {
        let params = json!({"id": "x"});
        assert_eq!(
            a2a_err(&a2a_line("GetTask", None, None, params.clone())),
            ErrorCode::VersionNotSupported
        );
        assert_eq!(
            a2a_err(&a2a_line("GetTask", None, Some("0.3"), params.clone())),
            ErrorCode::VersionNotSupported
        );
        assert!(
            ControlRequest::from_control_call(&a2a_line("GetTask", None, Some("1.0"), params))
                .is_ok()
        );
        assert!(
            ControlRequest::from_control_call(&a2a_line(
                "GetAgentCard",
                None,
                None,
                json!({"tenant": "p"})
            ))
            .is_ok()
        );
        assert!(
            ControlRequest::from_control_call(&a2a_line(
                "task_update",
                None,
                None,
                json!({"task": "x", "state": "TASK_STATE_WORKING"})
            ))
            .is_ok()
        );
    }

    /// Unsupported A2A features answer with their A2A error, not
    /// `invalid_request`.
    #[test]
    fn unsupported_a2a_features_have_their_codes() {
        let v = Some("1.0");
        assert_eq!(
            a2a_err(&a2a_line("GetExtendedAgentCard", None, v, Value::Null)),
            ErrorCode::UnsupportedOperation
        );
        assert_eq!(
            a2a_err(&a2a_line(
                "CreateTaskPushNotificationConfig",
                None,
                v,
                Value::Null
            )),
            ErrorCode::PushNotificationNotSupported
        );
        let push = json!({"message": {"messageId": "m", "role": "ROLE_USER", "parts": [{"text": "x"}]},
                          "configuration": {"taskPushNotificationConfig": {"url": "https://x"}}});
        assert_eq!(
            a2a_err(&a2a_line("SendMessage", None, v, push)),
            ErrorCode::PushNotificationNotSupported
        );
    }

    /// Bad A2A input is `invalid_request`: a malformed caller, params that
    /// are not the method's request, a state an assignee cannot report.
    #[test]
    fn bad_a2a_input_is_invalid_request() {
        let v = Some("1.0");
        assert_eq!(
            a2a_err(&a2a_line("GetTask", Some("nope"), v, json!({"id": "x"}))),
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            a2a_err(&a2a_line("GetTask", None, v, json!({"task": "x"}))),
            ErrorCode::InvalidRequest
        );
        for state in ["TASK_STATE_SUBMITTED", "TASK_STATE_CANCELED"] {
            assert_eq!(
                a2a_err(&a2a_line(
                    "task_update",
                    None,
                    None,
                    json!({"task": "x", "state": state})
                )),
                ErrorCode::InvalidRequest
            );
        }
    }

    /// Streaming calls are recognized as such; the tools ignore `caller`.
    #[test]
    fn streams_task_and_tools_ignore_caller() {
        let v = Some("1.0");
        let sub = ControlRequest::from_control_call(&a2a_line(
            "SubscribeToTask",
            None,
            v,
            json!({"id": "x"}),
        ))
        .unwrap();
        assert!(sub.streams_task());
        let get =
            ControlRequest::from_control_call(&a2a_line("GetTask", None, v, json!({"id": "x"})))
                .unwrap();
        assert!(!get.streams_task());
        let tool = ControlRequest::from_control_call(&a2a_line(
            "list_panels",
            Some("junk"),
            None,
            Value::Null,
        ))
        .unwrap();
        assert_eq!(tool, ControlRequest::ListPanels);
    }

    /// A fault is an error with its own code on the wire.
    #[test]
    fn a_fault_is_an_error_with_its_code() {
        let reply = ControlReply::response(
            Some("x".into()),
            ControlResponse::Fault {
                code: ErrorCode::TaskNotFound,
                message: "no such task".into(),
            },
        );
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"id": "x", "error": {"code": "task_not_found", "message": "no such task"}})
        );
    }

    /// Main's task tools decode to the A2A call each stands for, sends
    /// returning at once without history; a bad state name is refused.
    #[test]
    fn main_task_tools_decode_as_a2a() {
        let panel = PanelId::new();
        match ControlRequest::from_call(
            "delegate",
            &json!({"panel": panel.to_string(), "text": "go"}),
        )
        .unwrap()
        {
            ControlRequest::MainTask(A2aCall::SendMessage {
                request,
                stream: false,
            }) => {
                assert_eq!(request.tenant, Some(panel.to_string()));
                assert_eq!(request.message.render(), "go");
                assert!(request.message.task_id.is_none());
                let config = request.configuration.unwrap();
                assert!(config.return_immediately);
                assert_eq!(config.history_length, Some(0));
            }
            other => panic!("{other:?}"),
        }
        match ControlRequest::from_call("task_reply", &json!({"task": "t", "text": "yes"})).unwrap()
        {
            ControlRequest::MainTask(A2aCall::SendMessage { request, .. }) => {
                assert_eq!(request.message.task_id.as_deref(), Some("t"));
                assert!(request.tenant.is_none());
            }
            other => panic!("{other:?}"),
        }
        match ControlRequest::from_call("task_list", &json!({"state": "input-required"})).unwrap() {
            ControlRequest::MainTask(A2aCall::ListTasks(request)) => {
                assert_eq!(request.status, Some(TaskState::InputRequired));
                assert!(request.tenant.is_none());
                assert_eq!(request.include_artifacts, Some(false));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            ControlRequest::from_call("task_cancel", &json!({"task": "t"})).unwrap(),
            ControlRequest::MainTask(A2aCall::CancelTask(_))
        ));
        assert!(matches!(
            ControlRequest::from_call("task_get", &json!({"task": "t"})).unwrap(),
            ControlRequest::MainTask(A2aCall::GetTask(_))
        ));
        assert!(
            ControlRequest::from_call("task_list", &json!({"state": "done"}))
                .unwrap_err()
                .contains("unknown task state")
        );
        assert!(
            ControlRequest::from_call("delegate", &json!({"panel": panel.to_string()}))
                .unwrap_err()
                .contains("`text`")
        );
        assert_eq!(
            TaskState::from_name("TASK_STATE_AUTH_REQUIRED"),
            Some(TaskState::AuthRequired)
        );
        assert_eq!(TaskState::from_name("unspecified"), None);
    }
}
