//! The hooks `caucus init --install-hook` writes, run as Claude Code runs
//! them, on a machine whose `PATH` holds an older caucus: one that, like
//! 0.10.3, exits 2 on a hook kind it does not know. For `UserPromptSubmit`
//! that exit blocks the prompt, so no hook may pass it on.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use caucus::session::id::{PanelId, SessionId};

/// Every payload field a caucus hook kind reads, so one payload serves all.
const PAYLOAD: &str = r#"{"session_id":"c0","trigger":"manual","source":"startup","prompt":"hi","prompt_id":"p1","last_assistant_message":"done"}"#;

/// A scratch home with the hooks installed, and an older caucus to put first
/// on `PATH`.
struct Machine {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    old_bin: PathBuf,
    old_ran: PathBuf,
    empty: PathBuf,
    payload: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let empty = tmp.path().join("tmp");
        for dir in [&home, &repo, &empty] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(git.success());
        let init = Command::new(env!("CARGO_BIN_EXE_caucus"))
            .args(["init", "--install-hook"])
            .current_dir(&repo)
            .env("HOME", &home)
            .output()
            .unwrap();
        assert!(init.status.success(), "{init:?}");

        let old_bin = tmp.path().join("old-bin");
        let old_ran = tmp.path().join("old-ran");
        std::fs::create_dir_all(&old_bin).unwrap();
        let stub = old_bin.join("caucus");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho ran >> {}\n\
                 while [ $# -gt 0 ]; do\n\
                 if [ \"$1\" = --kind ]; then\n\
                 case \"$2\" in\n\
                 stop|tool-blocked|error|post-compact|session-start) ;;\n\
                 *) echo \"error: invalid value '$2' for '--kind <KIND>'\" >&2; exit 2 ;;\n\
                 esac\n\
                 fi\n\
                 shift\n\
                 done\n",
                old_ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let payload = tmp.path().join("payload.json");
        std::fs::write(&payload, PAYLOAD).unwrap();
        Self {
            _tmp: tmp,
            home,
            old_bin,
            old_ran,
            empty,
            payload,
        }
    }

    /// Every caucus hook command in the installed `settings.json`, with its
    /// event.
    fn hooks(&self) -> Vec<(String, String)> {
        let text = std::fs::read_to_string(self.home.join(".claude/settings.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut hooks = Vec::new();
        for (event, groups) in settings["hooks"].as_object().unwrap() {
            for group in groups.as_array().unwrap() {
                for hook in group["hooks"].as_array().unwrap() {
                    let command = hook["command"].as_str().unwrap();
                    if command.contains("caucus-turn-signal") {
                        hooks.push((event.clone(), command.to_string()));
                    }
                }
            }
        }
        hooks
    }

    /// Run `command` as Claude Code runs a hook: through the shell, the
    /// payload on stdin, in `env` and nothing else of this process's. The
    /// payload is a file, so a hook that exits without reading it is no
    /// failed write here.
    fn run(&self, command: &str, env: &[(&str, &str)]) -> Output {
        let path = format!("{}:/usr/bin:/bin", self.old_bin.display());
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", command])
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("TMPDIR", &self.empty)
            .stdin(std::fs::File::open(&self.payload).unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.spawn().unwrap().wait_with_output().unwrap()
    }

    fn old_ran(&self) -> bool {
        self.old_ran.exists()
    }
}

/// The installer writes a hook for every event a prompt or a turn passes
/// through, so every one is checked below.
#[test]
fn the_installer_writes_a_hook_for_every_event() {
    let machine = Machine::new();
    let mut events: Vec<String> = machine.hooks().into_iter().map(|(e, _)| e).collect();
    events.sort();
    assert_eq!(
        events,
        ["PostCompact", "SessionStart", "Stop", "UserPromptSubmit"]
    );
}

/// Outside a caucus panel, and in the panel of a caucus that names no binary
/// of its own, the older caucus on `PATH` runs and refuses `prompt-submit`;
/// every hook still exits 0 and writes nothing Claude Code would read.
#[test]
fn an_older_caucus_on_path_blocks_no_hook() {
    let machine = Machine::new();
    let session = SessionId::new().to_string();
    let panel = PanelId::new().to_string();
    let sock = machine.empty.join("gone.sock");
    let sock = sock.to_str().unwrap();
    let older_panel = [
        ("CAUCUS_SOCK", sock),
        ("CAUCUS_SESSION_ID", session.as_str()),
        ("CAUCUS_PANEL_ID", panel.as_str()),
    ];
    for env in [&[][..], &older_panel[..]] {
        for (event, command) in machine.hooks() {
            let out = machine.run(&command, env);
            assert_eq!(out.status.code(), Some(0), "{event} in {env:?}: {out:?}");
            assert!(out.stdout.is_empty(), "{event} in {env:?}: {out:?}");
        }
    }
    assert!(machine.old_ran(), "the older caucus was never reached");
}

/// In a panel of this caucus every hook posts through the binary that
/// spawned the panel (`CAUCUS_BIN`), never the older one on `PATH`.
#[test]
fn a_panels_hooks_post_through_the_caucus_that_spawned_it() {
    let machine = Machine::new();
    let session = SessionId::new().to_string();
    let panel = PanelId::new().to_string();
    let sock = machine.empty.join("caucus-test.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let sock = sock.to_str().unwrap();
    let env = [
        ("CAUCUS_SOCK", sock),
        ("CAUCUS_SESSION_ID", session.as_str()),
        ("CAUCUS_PANEL_ID", panel.as_str()),
        ("CAUCUS_BIN", env!("CARGO_BIN_EXE_caucus")),
    ];
    for (event, command) in machine.hooks() {
        let out = machine.run(&command, &env);
        assert_eq!(out.status.code(), Some(0), "{event}: {out:?}");
        assert!(out.stdout.is_empty(), "{event}: {out:?}");
        let line = posted(&listener);
        assert!(line.contains(&panel), "{event}: {line}");
    }
    assert!(!machine.old_ran(), "a panel's hook ran the caucus on PATH");
}

/// The line a hook posted to `listener`.
fn posted(listener: &UnixListener) -> String {
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let conn = loop {
        match listener.accept() {
            Ok((conn, _)) => break conn,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(std::time::Instant::now() < deadline, "no post arrived");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("accept: {e}"),
        }
    };
    conn.set_nonblocking(false).unwrap();
    let mut line = String::new();
    BufReader::new(conn).read_line(&mut line).unwrap();
    line
}
