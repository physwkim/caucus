//! `caucus task update` — a panel's report on the A2A task caucus handed it
//! (`docs/design.md` §13.7). It sends one `task_update` call on the session's
//! control socket as the panel (`caller`), so caucus can check the reporter is
//! the task's assignee.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::a2a::model::{Part, PartContent, Task, TaskState};
use crate::line_io::MAX_IPC_LINE_BYTES;
use crate::mcp::protocol::{ControlCall, ControlReply, ControlResponse};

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

/// Why a report did not go through.
#[derive(Debug)]
pub enum Failure {
    /// The report itself is wrong (bad file, too large) or caucus refused
    /// it; the message says which.
    Refused(String),
    /// The control socket could not be reached.
    Unreachable(String),
}

/// The `task_update` params for `update`, reading each artifact file.
pub fn params(update: &Update) -> Result<Value, String> {
    let mut artifacts: Vec<Value> = Vec::new();
    for (n, text) in update.artifacts.iter().enumerate() {
        artifacts.push(json!({
            "name": format!("artifact-{}", n + 1),
            "parts": [Part::text(text.clone())],
        }));
    }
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
        let part = Part {
            content: PartContent::Text(text),
            filename: Some(name.clone()),
            media_type: Some(media_type(path).to_string()),
            metadata: None,
        };
        artifacts.push(json!({"name": name, "parts": [part]}));
    }
    Ok(json!({
        "task": update.task,
        "state": update.state,
        "text": update.text,
        "artifacts": artifacts,
    }))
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

/// Send `update` on the control socket at `sock` as panel `caller`, and
/// return the task as caucus now has it.
pub fn run(sock: &Path, caller: &str, update: &Update) -> Result<Task, Failure> {
    let call = ControlCall {
        caller: Some(caller.to_string()),
        ..ControlCall::new(
            "task-update",
            "task_update",
            params(update).map_err(Failure::Refused)?,
        )
    };
    let mut line = serde_json::to_string(&call).map_err(|e| Failure::Refused(e.to_string()))?;
    if line.len() as u64 >= MAX_IPC_LINE_BYTES {
        return Err(Failure::Refused(format!(
            "the report is {} bytes, over the control socket's {MAX_IPC_LINE_BYTES}; \
             put the bulk in a file in your worktree and name it in --text",
            line.len()
        )));
    }
    line.push('\n');
    let mut stream = UnixStream::connect(sock)
        .map_err(|e| Failure::Unreachable(format!("connect to {}: {e}", sock.display())))?;
    stream
        .write_all(line.as_bytes())
        .map_err(|e| Failure::Unreachable(format!("write to {}: {e}", sock.display())))?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .map_err(|e| Failure::Unreachable(format!("read from {}: {e}", sock.display())))?;
    if reply.is_empty() {
        return Err(Failure::Unreachable(
            "caucus closed the control socket without a reply".into(),
        ));
    }
    let reply: ControlReply = serde_json::from_str(reply.trim_end())
        .map_err(|e| Failure::Refused(format!("unreadable reply: {e}")))?;
    match reply.into_result() {
        Ok(ControlResponse::A2a { response }) => serde_json::from_value(response)
            .map_err(|e| Failure::Refused(format!("unreadable task in the reply: {e}"))),
        Ok(other) => Err(Failure::Refused(format!("unexpected reply: {other:?}"))),
        Err(error) => Err(Failure::Refused(error.message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update() -> Update {
        Update {
            task: "t".into(),
            state: TaskState::Completed,
            text: Some("done".into()),
            artifacts: vec!["inline".into()],
            files: Vec::new(),
        }
    }

    /// The params are what `task_update` decodes: the state's proto name,
    /// inline artifacts numbered, a file as a text part carrying its name
    /// and media type.
    #[test]
    fn params_carry_state_text_and_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("report.md");
        std::fs::write(&file, "# result").unwrap();
        let mut u = update();
        u.files.push(file);
        let p = params(&u).unwrap();
        assert_eq!(p["state"], "TASK_STATE_COMPLETED");
        assert_eq!(p["text"], "done");
        assert_eq!(p["artifacts"][0]["name"], "artifact-1");
        assert_eq!(p["artifacts"][0]["parts"][0]["text"], "inline");
        assert_eq!(p["artifacts"][1]["name"], "report.md");
        assert_eq!(
            p["artifacts"][1]["parts"][0],
            json!({"text": "# result", "filename": "report.md", "mediaType": "text/markdown"})
        );
        let call = ControlCall {
            caller: Some(crate::session::id::PanelId::new().to_string()),
            ..ControlCall::new("x", "task_update", p)
        };
        assert!(crate::mcp::protocol::ControlRequest::from_control_call(&call).is_ok());
    }

    /// A file that is not text is refused before anything is sent.
    #[test]
    fn a_binary_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blob.bin");
        std::fs::write(&file, [0xff, 0xfe, 0x00]).unwrap();
        let mut u = update();
        u.files.push(file);
        assert!(params(&u).unwrap_err().contains("not UTF-8"));
    }

    /// No socket is `Unreachable`, which the command exits 3 on.
    #[test]
    fn a_missing_socket_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(&dir.path().join("none.sock"), "p", &update()).unwrap_err();
        assert!(matches!(err, Failure::Unreachable(_)), "{err:?}");
    }

    /// Over a real control socket the report arrives decoded as the
    /// panel's `task_update`, and the task in the reply comes back.
    #[tokio::test]
    async fn a_report_reaches_the_socket_as_the_panel() {
        use crate::a2a::store::Report;
        use crate::mcp::protocol::{A2aCall, ControlRequest};
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("control.sock");
        let mut server = crate::mcp::control_server::ControlServer::bind(
            &sock,
            crate::mcp::events::EventFeed::new().subscriber(),
            crate::session::id::SessionId::new(),
        )
        .unwrap();
        let panel = crate::session::id::PanelId::new();
        let client = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || run(&sock, &panel.to_string(), &update())
        });
        let job = server.jobs().recv().await.unwrap();
        match &job.request {
            ControlRequest::A2a {
                caller,
                call: A2aCall::TaskUpdate { task, report, .. },
            } => {
                assert_eq!(*caller, Some(panel));
                assert_eq!(task, "t");
                assert_eq!(*report, Report::Completed);
            }
            other => panic!("{other:?}"),
        }
        let task = json!({"id": "t", "contextId": "c",
            "status": {"state": "TASK_STATE_COMPLETED", "timestamp": "2026-12-14T00:00:00.000Z"}});
        job.reply
            .send(ControlResponse::A2a { response: task })
            .unwrap();
        let task = client.await.unwrap().unwrap();
        assert_eq!(task.status.state, TaskState::Completed);
    }
}
