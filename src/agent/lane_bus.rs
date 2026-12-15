//! Process-wide broadcast of persisted lane events — what a
//! `subscribe_lane_events` connection receives (`docs/design.md` §10.3).
//!
//! The only publisher is the manifest's disk write (`manifest::to_disk`): an
//! event is published once, after the write that persisted it succeeds. So the
//! stream is exactly the timeline on disk, in order, whichever mutator appended
//! the event — no producer can forget to publish, and a failed write publishes
//! nothing until a later write persists it.
//!
//! The bus is process-wide because manifests are also written off the event
//! loop (the worktree cleanup worker). A caucus process runs one session;
//! records carry their `session_id` so a reader can still filter.

use std::path::PathBuf;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::lane_event::LaneEvent;
use crate::session::id::{AgentId, PanelId, SessionId};

/// Records buffered per subscriber before the slowest one starts losing the
/// oldest (`broadcast::error::RecvError::Lagged`).
pub const BUS_CAPACITY: usize = 4096;

/// One lane event as published: the event plus the agent it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneEventRecord {
    pub session_id: SessionId,
    pub panel_id: PanelId,
    pub agent_id: AgentId,
    pub agent_name: String,
    pub role: String,
    /// The label the panel was spawned with (`spawn_role`'s `label`).
    pub label: Option<String>,
    /// The event's position in this agent's timeline (`Started` is 0). Per
    /// agent it runs without gaps, so a reader that lost the stream resumes
    /// from the manifest JSON at the next index.
    pub index: usize,
    pub lane_event: LaneEvent,
    /// The agent's conversation transcript (JSONL) as the manifest knew it when
    /// this event was persisted. On a `TurnCompleted` it is the transcript that
    /// turn just ended in.
    pub transcript_path: Option<PathBuf>,
    /// The host the panel runs on: a `list_hosts` name, `"local"` for this
    /// machine. `transcript_path` is a path on that host.
    pub host: String,
}

fn bus() -> &'static broadcast::Sender<LaneEventRecord> {
    static BUS: OnceLock<broadcast::Sender<LaneEventRecord>> = OnceLock::new();
    BUS.get_or_init(|| broadcast::channel(BUS_CAPACITY).0)
}

/// A receiver of every lane event persisted after this call.
pub fn subscribe() -> broadcast::Receiver<LaneEventRecord> {
    bus().subscribe()
}

/// Publish one persisted event. Called only by `manifest::to_disk`.
pub(super) fn publish(record: LaneEventRecord) {
    // No subscriber is the normal case; the error only says so.
    let _ = bus().send(record);
}
