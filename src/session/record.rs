//! Persistent session record — the on-disk shape that powers `caucus resume`
//! (`docs/design.md` §3, §10).
//!
//! caucus sessions are otherwise ephemeral: when caucus exits the agent
//! processes die. Per-agent manifests persist under `agents/`, but there is no
//! single file describing the *roster* — which roles, in which order, with
//! which CLI/model/worktree/conversation-id. [`SessionRecord`] is that file:
//! the [`crate::session::Multiplexer`] writes `<session_root>/session.json`
//! whenever the roster changes, and `caucus resume` reads it back to recreate
//! the panels.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::render::LayoutMode;
use crate::role::spec::AgentCli;

use super::id::{AgentId, PanelId, SessionId};

/// File name of the session record under a session root.
pub const SESSION_RECORD_FILE: &str = "session.json";

/// One panel as captured for resume — enough to re-spawn it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PanelRecord {
    /// Role name (`architect`, `backend`, ...).
    pub role: String,
    /// Backend CLI the panel ran (`claude` / `codex`).
    pub agent_cli: AgentCli,
    /// Model override, if any.
    #[serde(default)]
    pub model: Option<String>,
    /// The label `spawn_role` was given; every relaunch of the lane keeps it.
    #[serde(default)]
    pub label: Option<String>,
    /// Position in the panel/focus-cycle order — panels resume in this order.
    pub order_index: usize,
    /// Whether this panel was the main worker. Persisted independently from
    /// `order_index` so moving panels in the UI cannot reassign the main role
    /// on resume. Old records omit this and fall back to `order_index == 0`.
    #[serde(default)]
    pub is_main: bool,
    /// Git branch of the panel's worktree, if it had one. The branch persists
    /// across shutdown (it holds the agent's commits); resume re-attaches a
    /// worktree on it via `crate::worktree::manager::attach`.
    #[serde(default)]
    pub worktree_branch: Option<String>,
    /// Claude Code conversation id, when the agent emitted one. `claude
    /// --resume <id>` continues the conversation on the resume launch path.
    #[serde(default)]
    pub claude_session_id: Option<String>,
    /// The `hosts.toml` sub-host the panel ran on; `None` for this machine.
    #[serde(default)]
    pub host: Option<String>,
    /// The agent the panel ran. Resume reads a sub-host panel's manifest
    /// through it, to re-adopt the panel if its host still runs it.
    #[serde(default)]
    pub agent_id: Option<AgentId>,
    /// The panel's id when the record was written. Panel ids are fresh on
    /// every launch, so resume moves the panel's tasks from this id to the
    /// new one (`docs/design.md` §13.3).
    #[serde(default)]
    pub panel_id: Option<PanelId>,
    /// Whether the lane's claude signals could be told its own, once its
    /// first signal decided it. A panel re-adopting that claude, still
    /// running, starts from it; a relaunched one starts a new claude.
    #[serde(default, skip_serializing_if = "Attribution::is_unknown")]
    pub attribution: Attribution,
}

/// Whether a claude lane's hook signals can be told its own
/// (`docs/design.md` §7.10): decided once, by its first signal that is not a
/// nested claude's, and kept for that claude's life, a re-adoption included.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    /// No deciding signal yet.
    #[default]
    Unknown,
    /// Its own claude proved itself: a later unproven signal is a claude it
    /// started whose hook could not tell, and only that signal is dropped.
    Proven,
    /// Its first signal could not be attributed. Its own claude gives no
    /// `CLAUDE_PID` to what it starts, so a claude it starts reads as born
    /// from none: every signal is dropped.
    Untracked,
}

impl Attribution {
    fn is_unknown(&self) -> bool {
        *self == Self::Unknown
    }
}

impl PanelRecord {
    /// A fresh worktree directory for this panel's resumed lane under
    /// `<repo>/.caucus/worktrees/`.
    pub fn resume_worktree_path(&self, repo: &Path, session_id: SessionId) -> PathBuf {
        let id = session_id.to_string();
        let suffix: String = id
            .chars()
            .rev()
            .take(8)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        repo.join(".caucus").join("worktrees").join(format!(
            "{suffix}-{}-resume{}",
            crate::worktree::manager::role_slug(&self.role),
            self.order_index
        ))
    }
}

/// The persistent record of one caucus session — written to
/// `<session_root>/session.json` and read back by `caucus resume`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionRecord {
    pub id: SessionId,
    /// Free-form topic the team was convened around.
    pub topic: String,
    /// Git repository the session was launched in.
    pub repo_path: PathBuf,
    pub created_at: DateTime<Utc>,
    /// Panel arrangement mode at the time of the write.
    #[serde(default)]
    pub layout_mode: LayoutMode,
    /// Panels, in `order_index` order.
    #[serde(default)]
    pub panels: Vec<PanelRecord>,
    /// Per-role spawn high-water mark (`role` → highest `<role>-N` index ever
    /// assigned this session). Monotonic and never decremented, so it survives
    /// killed panels. Resume restores it as a *floor* on the in-memory counter
    /// so the next worktree branch index continues past every index ever used,
    /// instead of restarting from 1 and colliding with a surviving branch.
    /// Old records omit it (empty map → the pre-persist recount behaviour).
    #[serde(default)]
    pub role_counts: std::collections::HashMap<String, usize>,
    /// The `--roles-file` the session's roles came from (absolute), which
    /// `caucus resume` loads again unless it is given another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles_file: Option<PathBuf>,
    /// The `caucus --sock` control socket path (absolute), which `caucus
    /// resume` binds again unless it is given another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_sock: Option<PathBuf>,
}

/// Errors reading or writing a [`SessionRecord`].
#[derive(Debug, thiserror::Error)]
pub enum SessionRecordError {
    #[error("session record io: {0}")]
    Io(#[from] std::io::Error),
    #[error("session record json: {0}")]
    Json(#[from] serde_json::Error),
}

impl SessionRecord {
    /// `<session_root>/session.json`.
    pub fn path(session_root: &Path) -> PathBuf {
        session_root.join(SESSION_RECORD_FILE)
    }

    /// Atomically write the record to `<session_root>/session.json`.
    ///
    /// Single owner of session-record persistence: the multiplexer calls this
    /// whenever the roster changes. Write-to-temp + rename so a relaunch never
    /// reads a half-written file.
    pub fn write(&self, session_root: &Path) -> Result<(), SessionRecordError> {
        std::fs::create_dir_all(session_root)?;
        let path = Self::path(session_root);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Read a record from `<session_root>/session.json`.
    pub fn read(session_root: &Path) -> Result<Self, SessionRecordError> {
        let bytes = std::fs::read(Self::path(session_root))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Look up one session's record by id under `<repo>/.caucus/sessions/`.
    pub fn read_for_id(repo: &Path, id: SessionId) -> Result<Self, SessionRecordError> {
        Self::read(&session_root(repo, id))
    }
}

/// `<repo>/.caucus/sessions/`. The directory `caucus gc` enumerates to find
/// both parseable records and orphaned session directories.
pub(crate) fn sessions_dir(repo: &Path) -> PathBuf {
    repo.join(".caucus").join("sessions")
}

/// `<repo>/.caucus/sessions/<id>/` — the on-disk root of one session. The
/// single place the per-session path layout is spelled, so `caucus gc` and the
/// resume path agree on where a session's state lives.
pub fn session_root(repo: &Path, id: SessionId) -> PathBuf {
    sessions_dir(repo).join(id.to_string())
}

/// Scan `<repo>/.caucus/sessions/*/session.json` for resumable sessions,
/// newest first (`created_at` descending). Directories without a parseable
/// `session.json` are skipped — a corrupt or partial record is not resumable.
pub fn discover(repo: &Path) -> Vec<SessionRecord> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(sessions_dir(repo)) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        match SessionRecord::read(&path) {
            Ok(record) => found.push(record),
            // A directory without a `session.json` is simply not a session
            // dir — silent. A present-but-unreadable record is corruption the
            // user is silently losing on `resume`; surface it so they know
            // that session was dropped, not absent.
            Err(SessionRecordError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                warn!(dir = %path.display(), error = %err, "skipping unreadable session record");
            }
        }
    }
    found.sort_by_key(|r| std::cmp::Reverse(r.created_at));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SessionRecord {
        SessionRecord {
            id: SessionId::new(),
            topic: "ship resume".into(),
            repo_path: PathBuf::from("/repo"),
            created_at: Utc::now(),
            layout_mode: LayoutMode::MainVertical,
            panels: vec![
                PanelRecord {
                    role: "main".into(),
                    agent_cli: AgentCli::Claude,
                    model: None,
                    label: None,
                    order_index: 0,
                    is_main: true,
                    worktree_branch: None,
                    claude_session_id: Some("conv-abc".into()),
                    host: None,
                    agent_id: None,
                    panel_id: None,
                    attribution: Default::default(),
                },
                PanelRecord {
                    role: "backend".into(),
                    agent_cli: AgentCli::Codex,
                    model: Some("gpt-5".into()),
                    label: Some("db-migrations".into()),
                    order_index: 1,
                    is_main: false,
                    worktree_branch: Some("caucus/s1/backend".into()),
                    claude_session_id: None,
                    host: Some("build-1".into()),
                    agent_id: Some(AgentId::new()),
                    panel_id: None,
                    attribution: Default::default(),
                },
            ],
            role_counts: std::collections::HashMap::from([("backend".to_string(), 2)]),
            roles_file: Some(PathBuf::from("/gate/roles.toml")),
            control_sock: Some(PathBuf::from("/gate/caucus-ctl.sock")),
        }
    }

    #[test]
    fn session_record_round_trips_through_json() {
        let rec = sample();
        let json = serde_json::to_string_pretty(&rec).unwrap();
        let back: SessionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(rec, back);
    }

    #[test]
    fn write_then_read_round_trips_on_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rec = sample();
        rec.write(tmp.path()).unwrap();
        assert!(SessionRecord::path(tmp.path()).is_file());
        let back = SessionRecord::read(tmp.path()).unwrap();
        assert_eq!(rec, back);
    }

    /// Old on-disk JSON without the newer optional fields still parses —
    /// `layout_mode`, `panels`, and the per-panel optionals are serde-default.
    #[test]
    fn minimal_json_parses_via_serde_defaults() {
        let id = SessionId::new();
        let json = serde_json::json!({
            "id": id,
            "topic": "legacy",
            "repo_path": "/repo",
            "created_at": "2026-05-16T00:00:00Z",
        })
        .to_string();
        let rec: SessionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(rec.id, id);
        assert_eq!(rec.layout_mode, LayoutMode::Tiled);
        assert!(rec.panels.is_empty());
    }

    /// `discover` finds written `session.json` files and skips a directory
    /// whose record is corrupt.
    #[test]
    fn discover_finds_written_records_and_skips_corrupt() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path();

        let rec = sample();
        let root = repo
            .join(".caucus")
            .join("sessions")
            .join(rec.id.to_string());
        rec.write(&root).unwrap();

        // A sibling directory with a corrupt record — must be skipped, not
        // panic the scan.
        let corrupt = repo.join(".caucus").join("sessions").join("garbage");
        std::fs::create_dir_all(&corrupt).unwrap();
        std::fs::write(corrupt.join(SESSION_RECORD_FILE), b"{not json").unwrap();

        let found = discover(repo);
        assert_eq!(found.len(), 1, "only the valid record is discoverable");
        assert_eq!(found[0].id, rec.id);
    }

    /// A `PanelRecord` written without the optional fields still parses.
    #[test]
    fn minimal_panel_record_parses() {
        let json = serde_json::json!({
            "role": "reviewer",
            "agent_cli": "claude",
            "order_index": 2,
        })
        .to_string();
        let pr: PanelRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(pr.role, "reviewer");
        assert_eq!(pr.order_index, 2);
        assert!(!pr.is_main);
        assert!(pr.model.is_none());
        assert!(pr.worktree_branch.is_none());
        assert!(pr.claude_session_id.is_none());
    }
}
