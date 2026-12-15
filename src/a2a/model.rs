//! The A2A v1.0 data model as caucus uses it (`docs/design.md` §13.1), in
//! ProtoJSON: camelCase fields, enums as their proto names, timestamps as
//! UTC ISO 8601 with milliseconds. Unknown fields are ignored on input, as
//! the spec asks (§5.7).
//!
//! These are wire types only. Which states a task may move between is the
//! store's business ([`super::store`]); nothing here can change a task.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// The protocol version this binding speaks (`A2A-Version`, §3.6).
pub const PROTOCOL_VERSION: &str = "1.0";

/// The custom binding's identifier (§5.8): A2A over the control socket's
/// line-delimited JSON.
pub const BINDING_URI: &str = "urn:caucus:a2a:control-socket:v1";

/// `TaskState`. `Unspecified` exists only so a `ListTasks` filter can name
/// it ("no filter"); no task is ever in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskState {
    #[serde(rename = "TASK_STATE_UNSPECIFIED")]
    Unspecified,
    #[serde(rename = "TASK_STATE_SUBMITTED")]
    Submitted,
    #[serde(rename = "TASK_STATE_WORKING")]
    Working,
    #[serde(rename = "TASK_STATE_COMPLETED")]
    Completed,
    #[serde(rename = "TASK_STATE_FAILED")]
    Failed,
    #[serde(rename = "TASK_STATE_CANCELED")]
    Canceled,
    #[serde(rename = "TASK_STATE_INPUT_REQUIRED")]
    InputRequired,
    #[serde(rename = "TASK_STATE_REJECTED")]
    Rejected,
    #[serde(rename = "TASK_STATE_AUTH_REQUIRED")]
    AuthRequired,
}

impl TaskState {
    /// Completed, failed, canceled or rejected: the task can never change
    /// again.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Canceled | Self::Rejected
        )
    }

    /// Terminal or interrupted (input / auth required): the delegator has to
    /// act or know (§13.2) — where a blocking `SendMessage` returns.
    pub fn is_settled(self) -> bool {
        self.is_terminal() || matches!(self, Self::InputRequired | Self::AuthRequired)
    }

    /// The proto name, as on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "TASK_STATE_UNSPECIFIED",
            Self::Submitted => "TASK_STATE_SUBMITTED",
            Self::Working => "TASK_STATE_WORKING",
            Self::Completed => "TASK_STATE_COMPLETED",
            Self::Failed => "TASK_STATE_FAILED",
            Self::Canceled => "TASK_STATE_CANCELED",
            Self::InputRequired => "TASK_STATE_INPUT_REQUIRED",
            Self::Rejected => "TASK_STATE_REJECTED",
            Self::AuthRequired => "TASK_STATE_AUTH_REQUIRED",
        }
    }

    /// The state `name` spells: its proto name or its words, any case, with
    /// `-` or `_` for the spaces (`input-required`). Unspecified is never
    /// named.
    pub fn from_name(name: &str) -> Option<Self> {
        let words = name.trim().to_ascii_lowercase().replace(['-', '_'], " ");
        let words = words.strip_prefix("task state ").unwrap_or(&words);
        [
            Self::Submitted,
            Self::Working,
            Self::Completed,
            Self::Failed,
            Self::Canceled,
            Self::InputRequired,
            Self::Rejected,
            Self::AuthRequired,
        ]
        .into_iter()
        .find(|s| s.words() == words)
    }

    /// Lower-case words for text meant for an agent (`input required`).
    pub fn words(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Submitted => "submitted",
            Self::Working => "working",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::InputRequired => "input required",
            Self::Rejected => "rejected",
            Self::AuthRequired => "auth required",
        }
    }
}

/// `Role` of a message's sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    #[serde(rename = "ROLE_USER")]
    User,
    #[serde(rename = "ROLE_AGENT")]
    Agent,
}

/// `Part.content`, a proto `oneof`: exactly one of these keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PartContent {
    Text(String),
    /// Base64 bytes. Accepted by the decoder only to be refused: a terminal
    /// panel cannot take them.
    Raw(String),
    Url(String),
    Data(Value),
}

/// `Part`: the smallest unit of content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    #[serde(flatten)]
    pub content: PartContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl Part {
    /// A plain text part.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: PartContent::Text(text.into()),
            filename: None,
            media_type: None,
            metadata: None,
        }
    }

    /// The part as text for a terminal: text as is, data as compact JSON,
    /// a URL in angle brackets with its file name. `None` for raw bytes.
    pub fn render(&self) -> Option<String> {
        Some(match &self.content {
            PartContent::Text(text) => text.clone(),
            PartContent::Data(value) => value.to_string(),
            PartContent::Url(url) => match &self.filename {
                Some(name) => format!("{name} <{url}>"),
                None => format!("<{url}>"),
            },
            PartContent::Raw(_) => return None,
        })
    }
}

/// `Message`: one turn of the conversation about a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub message_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub context_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub task_id: Option<String>,
    pub role: Role,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_task_ids: Vec<String>,
}

impl Message {
    /// A user message of one text part, on `task` if it continues one.
    pub fn user_text(text: impl Into<String>, task: Option<String>) -> Self {
        Self {
            message_id: uuid::Uuid::new_v4().to_string(),
            context_id: None,
            task_id: task,
            role: Role::User,
            parts: vec![Part::text(text)],
            metadata: None,
            extensions: Vec::new(),
            reference_task_ids: Vec::new(),
        }
    }

    /// Every part rendered for a terminal ([`Part::render`]), one per line.
    pub fn render(&self) -> String {
        self.parts
            .iter()
            .filter_map(Part::render)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `TaskStatus`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatus {
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(with = "timestamp")]
    pub timestamp: DateTime<Utc>,
}

/// `Artifact`: an output of a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub artifact_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
}

/// `Task`. `artifacts` / `history` are `None` when the response leaves them
/// out (`includeArtifacts: false`, `historyLength: 0`), which ProtoJSON
/// renders as the field being absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub context_id: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Vec<Artifact>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<Message>>,
}

impl Task {
    /// Keep at most the `n` most recent history messages (§3.2.4): `None`
    /// keeps all, `0` leaves the field out.
    pub fn with_history_length(mut self, n: Option<i32>) -> Self {
        match n {
            None => {}
            Some(n) if n <= 0 => self.history = None,
            Some(n) => {
                if let Some(history) = &mut self.history {
                    let keep = usize::try_from(n).unwrap_or(usize::MAX);
                    let drop = history.len().saturating_sub(keep);
                    history.drain(..drop);
                }
            }
        }
        self
    }
}

/// `TaskStatusUpdateEvent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusUpdateEvent {
    pub task_id: String,
    pub context_id: String,
    pub status: TaskStatus,
}

/// `TaskArtifactUpdateEvent`. caucus sends each artifact whole, so `append`
/// is false and `lastChunk` true.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskArtifactUpdateEvent {
    pub task_id: String,
    pub context_id: String,
    pub artifact: Artifact,
    #[serde(default)]
    pub append: bool,
    #[serde(default)]
    pub last_chunk: bool,
}

/// `StreamResponse`, a proto `oneof`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamResponse {
    Task(Box<Task>),
    Message(Box<Message>),
    StatusUpdate(Box<TaskStatusUpdateEvent>),
    ArtifactUpdate(Box<TaskArtifactUpdateEvent>),
}

impl StreamResponse {
    /// The task this item is about.
    pub fn task_id(&self) -> Option<&str> {
        match self {
            Self::Task(t) => Some(&t.id),
            Self::Message(m) => m.task_id.as_deref(),
            Self::StatusUpdate(e) => Some(&e.task_id),
            Self::ArtifactUpdate(e) => Some(&e.task_id),
        }
    }
}

/// `SendMessageResponse`. caucus always answers with a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SendMessageResponse {
    pub task: Task,
}

/// `SendMessageConfiguration`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageConfiguration {
    #[serde(default)]
    pub accepted_output_modes: Vec<String>,
    /// Push notifications are not supported; a request that sets this is
    /// refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_push_notification_config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_length: Option<i32>,
    #[serde(default)]
    pub return_immediately: bool,
}

/// `SendMessageRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub tenant: Option<String>,
    pub message: Message,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration: Option<SendMessageConfiguration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// `GetTaskRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTaskRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub tenant: Option<String>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_length: Option<i32>,
}

/// `ListTasksRequest`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListTasksRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub tenant: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_size: Option<i32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub page_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_length: Option<i32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_timestamp"
    )]
    pub status_timestamp_after: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_artifacts: Option<bool>,
}

/// `ListTasksResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListTasksResponse {
    pub tasks: Vec<Task>,
    pub next_page_token: String,
    pub page_size: i32,
    pub total_size: i32,
}

/// `CancelTaskRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelTaskRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub tenant: Option<String>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// `SubscribeToTaskRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeToTaskRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty"
    )]
    pub tenant: Option<String>,
    pub id: String,
}

/// `AgentInterface`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInterface {
    pub url: String,
    pub protocol_binding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    pub protocol_version: String,
}

/// `AgentCapabilities`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    pub streaming: bool,
    pub push_notifications: bool,
    pub extended_agent_card: bool,
}

/// `AgentSkill`. Also the shape of a `[[roles.<r>.skills]]` entry in
/// roles.toml (its keys are single words, the same in either case).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
}

/// `AgentCard`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCard {
    pub name: String,
    pub description: String,
    pub supported_interfaces: Vec<AgentInterface>,
    pub version: String,
    pub capabilities: AgentCapabilities,
    pub default_input_modes: Vec<String>,
    pub default_output_modes: Vec<String>,
    pub skills: Vec<AgentSkill>,
}

/// Read an optional string, an empty one reading as absent — the ProtoJSON
/// default a proto client may send for an unset string field.
fn non_empty<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.filter(|s| !s.is_empty()))
}

/// ProtoJSON timestamp: UTC, `Z`, milliseconds (§5.6.1).
pub fn format_timestamp(ts: &DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_timestamp(raw: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(raw)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("invalid timestamp `{raw}`: {e}"))
}

mod timestamp {
    use super::*;

    pub fn serialize<S: Serializer>(ts: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format_timestamp(ts))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        let raw = String::deserialize(d)?;
        parse_timestamp(&raw).map_err(serde::de::Error::custom)
    }
}

mod optional_timestamp {
    use super::*;

    pub fn serialize<S: Serializer>(ts: &Option<DateTime<Utc>>, s: S) -> Result<S::Ok, S::Error> {
        match ts {
            Some(ts) => s.serialize_str(&format_timestamp(ts)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DateTime<Utc>>, D::Error> {
        match Option::<String>::deserialize(d)?.filter(|s| !s.is_empty()) {
            Some(raw) => parse_timestamp(&raw)
                .map(Some)
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A part is one `oneof` key beside its optional fields, both ways.
    #[test]
    fn part_round_trips_as_a_oneof_key() {
        let part: Part = serde_json::from_value(
            json!({"text": "hi", "filename": "a.md", "mediaType": "text/markdown"}),
        )
        .unwrap();
        assert_eq!(part.content, PartContent::Text("hi".into()));
        assert_eq!(part.media_type.as_deref(), Some("text/markdown"));
        assert_eq!(
            serde_json::to_value(&part).unwrap(),
            json!({"text": "hi", "filename": "a.md", "mediaType": "text/markdown"})
        );
        let data: Part = serde_json::from_value(json!({"data": {"k": [1]}})).unwrap();
        assert_eq!(data.render().as_deref(), Some(r#"{"k":[1]}"#));
        let raw: Part = serde_json::from_value(json!({"raw": "AAEC"})).unwrap();
        assert_eq!(raw.render(), None);
    }

    /// The spec's own example request parses, with unknown fields ignored
    /// and an empty `contextId` reading as unset.
    #[test]
    fn send_message_request_parses_the_spec_example() {
        let req: SendMessageRequest = serde_json::from_value(json!({
            "message": {
                "role": "ROLE_USER",
                "parts": [{"text": "Book me a flight"}],
                "messageId": "msg-1",
                "contextId": "",
                "futureField": 1
            },
            "configuration": {"returnImmediately": true}
        }))
        .unwrap();
        assert_eq!(req.message.role, Role::User);
        assert_eq!(req.message.context_id, None);
        assert!(req.configuration.unwrap().return_immediately);
    }

    /// States and stream items use the proto names and camelCase keys.
    #[test]
    fn stream_response_uses_proto_names() {
        let ts = parse_timestamp("2026-12-14T09:00:00Z").unwrap();
        let item = StreamResponse::StatusUpdate(Box::new(TaskStatusUpdateEvent {
            task_id: "t".into(),
            context_id: "c".into(),
            status: TaskStatus {
                state: TaskState::InputRequired,
                message: None,
                timestamp: ts,
            },
        }));
        assert_eq!(
            serde_json::to_value(&item).unwrap(),
            json!({"statusUpdate": {"taskId": "t", "contextId": "c",
                "status": {"state": "TASK_STATE_INPUT_REQUIRED",
                           "timestamp": "2026-12-14T09:00:00.000Z"}}})
        );
    }

    /// `historyLength`: unset keeps all, 0 drops the field, n keeps the
    /// newest n.
    #[test]
    fn history_length_trims_from_the_oldest() {
        let msg = |id: &str| Message {
            message_id: id.into(),
            context_id: None,
            task_id: None,
            role: Role::User,
            parts: vec![Part::text(id)],
            metadata: None,
            extensions: Vec::new(),
            reference_task_ids: Vec::new(),
        };
        let task = Task {
            id: "t".into(),
            context_id: "c".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: Utc::now(),
            },
            artifacts: None,
            history: Some(vec![msg("a"), msg("b"), msg("c")]),
        };
        let ids = |t: Task| -> Option<Vec<String>> {
            t.history
                .map(|h| h.into_iter().map(|m| m.message_id).collect())
        };
        assert_eq!(
            ids(task.clone().with_history_length(None)).unwrap().len(),
            3
        );
        assert_eq!(ids(task.clone().with_history_length(Some(0))), None);
        assert_eq!(
            ids(task.with_history_length(Some(2))).unwrap(),
            vec!["b".to_string(), "c".to_string()]
        );
    }
}
