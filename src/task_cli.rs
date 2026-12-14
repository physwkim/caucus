//! `caucus task update` — a panel's report on the A2A task caucus handed it
//! (`docs/design.md` §13.7). It posts one [`TaskReportSignal`] on the panel's
//! signal socket (`CAUCUS_SOCK`), the channel `caucus signal` uses, so a panel
//! on a sub-host reports through its daemon the way a local panel reports to
//! caucus. The line is fire-and-forget like a note: caucus tells a refused
//! report back to the panel as a `[task <id> from caucus]` message.

use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::a2a::model::{Part, PartContent, TaskState};
use crate::a2a::store::{NewArtifact, ReportParams, TaskId};
use crate::line_io::MAX_IPC_LINE_BYTES;
use crate::session::id::{PanelId, SessionId};
use crate::signal::TaskReportSignal;

/// One report, as the command line gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub task: String,
    pub state: TaskState,
    pub text: Option<String>,
    /// `--artifact`: inline text artifacts, in order.
    pub artifacts: Vec<String>,
    /// `--artifact-file`: files sent as text artifacts, in order.
    pub files: Vec<PathBuf>,
}

/// Why a report did not go out.
#[derive(Debug)]
pub enum Failure {
    /// The report itself is wrong (no such task id shape, unreadable or
    /// binary file, too large); nothing was sent.
    Invalid(String),
    /// The signal socket could not be reached.
    Unreachable(String),
}

/// The report `update` stands for, with each artifact file read.
pub fn report(update: &Update) -> Result<ReportParams, String> {
    update.task.parse::<TaskId>().map_err(|_| {
        format!(
            "`{}` is not a task id; copy it from the [task <id> from …] message",
            update.task
        )
    })?;
    let mut artifacts: Vec<NewArtifact> = update
        .artifacts
        .iter()
        .enumerate()
        .map(|(n, text)| NewArtifact {
            name: Some(format!("artifact-{}", n + 1)),
            parts: vec![Part::text(text.clone())],
        })
        .collect();
    for path in &update.files {
        let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let text = String::from_utf8(bytes).map_err(|_| {
            format!(
                "{} is not UTF-8 text; a task artifact is text — name the file in --text instead",
                path.display()
            )
        })?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        artifacts.push(NewArtifact {
            name: Some(name.clone()),
            parts: vec![Part {
                content: PartContent::Text(text),
                filename: Some(name),
                media_type: Some(media_type(path).to_string()),
                metadata: None,
            }],
        });
    }
    Ok(ReportParams {
        task: update.task.clone(),
        state: update.state,
        text: update.text.clone(),
        artifacts,
    })
}

/// The media type a file's extension names; plain text otherwise.
pub fn media_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "diff" | "patch" => "text/x-diff",
        _ => "text/plain",
    }
}

/// Post `update` as panel `panel` of `session` on the signal socket `sock`.
pub fn run(
    sock: &Path,
    session: SessionId,
    panel: PanelId,
    update: &Update,
) -> Result<(), Failure> {
    let signal = TaskReportSignal {
        session_id: session,
        panel_id: panel,
        ts: Utc::now(),
        report: report(update).map_err(Failure::Invalid)?,
    };
    let size = serde_json::to_string(&signal)
        .map_err(|e| Failure::Invalid(e.to_string()))?
        .len() as u64;
    if size >= MAX_IPC_LINE_BYTES {
        return Err(Failure::Invalid(format!(
            "the report is {size} bytes, over the signal socket's {MAX_IPC_LINE_BYTES}; \
             put the bulk in a file in your worktree and name it in --text"
        )));
    }
    crate::signal::post::run_task_report(sock, &signal)
        .map_err(|e| Failure::Unreachable(format!("{e:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::SignalEvent;
    use crate::signal::server::SignalServer;

    fn update() -> Update {
        Update {
            task: uuid::Uuid::new_v4().to_string(),
            state: TaskState::Completed,
            text: Some("done".into()),
            artifacts: vec!["inline".into()],
            files: Vec::new(),
        }
    }

    /// The report carries the state, inline artifacts numbered, and a file
    /// as a text part with its name and media type.
    #[test]
    fn a_report_carries_state_text_and_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("report.md");
        std::fs::write(&file, "# result").unwrap();
        let mut u = update();
        u.files.push(file);
        let r = report(&u).unwrap();
        assert_eq!(r.state, TaskState::Completed);
        assert_eq!(r.text.as_deref(), Some("done"));
        assert_eq!(r.artifacts[0].name.as_deref(), Some("artifact-1"));
        assert_eq!(r.artifacts[1].name.as_deref(), Some("report.md"));
        let part = &r.artifacts[1].parts[0];
        assert_eq!(part.filename.as_deref(), Some("report.md"));
        assert_eq!(part.media_type.as_deref(), Some("text/markdown"));
        assert!(
            r.decode().is_ok(),
            "the runtime accepts what the CLI builds"
        );
    }

    /// What is wrong with the report itself is refused before anything is
    /// sent: an id that is not one, a file that is not text.
    #[test]
    fn a_bad_id_or_binary_file_is_refused_locally() {
        let mut u = update();
        u.task = "T-7".into();
        assert!(report(&u).unwrap_err().contains("not a task id"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blob.bin");
        std::fs::write(&file, [0xff, 0xfe, 0x00]).unwrap();
        let mut u = update();
        u.files.push(file);
        assert!(report(&u).unwrap_err().contains("not UTF-8"));
    }

    /// No socket is `Unreachable`, which the command exits 3 on.
    #[test]
    fn a_missing_socket_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            &dir.path().join("none.sock"),
            SessionId::new(),
            PanelId::new(),
            &update(),
        )
        .unwrap_err();
        assert!(matches!(err, Failure::Unreachable(_)), "{err:?}");
    }

    /// The report arrives on the signal socket as the panel's
    /// `TaskReport` line, queued by the time the command returns.
    #[tokio::test]
    async fn a_report_reaches_the_signal_socket_as_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("signal.sock");
        let mut server = SignalServer::bind(&sock).unwrap();
        let (session, panel) = (SessionId::new(), PanelId::new());
        let u = update();
        let task = u.task.clone();
        tokio::task::spawn_blocking(move || run(&sock, session, panel, &u))
            .await
            .unwrap()
            .unwrap();
        // Queued before the command returned, so ahead of a later Stop.
        let (event, _) = server.signals().try_recv().unwrap();
        match event {
            SignalEvent::TaskReport(r) => {
                assert_eq!((r.session_id, r.panel_id), (session, panel));
                assert_eq!(r.report.task, task);
                assert_eq!(r.report.state, TaskState::Completed);
            }
            other => panic!("{other:?}"),
        }
    }
}
