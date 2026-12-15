use super::*;
use tempfile::TempDir;

pub(crate) fn area() -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: 120,
        height: 40,
    }
}

/// Build a multiplexer rooted in a temp dir. The tokio runtime is needed
/// because `SignalServer::bind` and `CleanupQueue::spawn` call
/// `tokio::spawn`. Its claude panels run their hooks from a Claude Code
/// config in the temp dir, where caucus's hooks are installed, and its
/// claude is taken as proven.
pub(crate) fn mux(tmp: &TempDir) -> Multiplexer {
    let session = Session::new("test", tmp.path().to_path_buf());
    let config = Config::load(tmp.path()).unwrap();
    let (mut mux, _signal, _control) =
        Multiplexer::new(session, config, area(), 'a', LaunchMode::Fresh).unwrap();
    let claude_dir = tmp.path().join(".claude-config");
    crate::init::install_claude_hook(&claude_dir).unwrap();
    mux.claude_dir = Some(claude_dir);
    mux.claude = crate::agent::claude_proof::ClaudeProof::passed();
    mux
}

/// Point `mux`'s claude panels at a Claude Code config without caucus's
/// hooks.
pub(crate) fn without_claude_hooks(mux: &mut Multiplexer, tmp: &TempDir) {
    mux.claude_dir = Some(tmp.path().join("bare-claude-config"));
}

/// Make `mux`'s `claude` one too old to prove its hook signals.
pub(crate) fn old_claude(mux: &mut Multiplexer, _tmp: &TempDir) {
    mux.claude = crate::agent::claude_proof::ClaudeProof::scripted(|| {
        Err("claude 2.1.200 predates 2.1.246: update claude to ≥2.1.246".into())
    });
}

/// Make `mux`'s machine one where a claude's birth environment cannot be
/// read, as its hooks would read it.
pub(crate) fn unreadable_claude(mux: &mut Multiplexer, _tmp: &TempDir) {
    mux.claude = crate::agent::claude_proof::ClaudeProof::scripted(|| {
        Err("this OS's birth-env read failed for claude".into())
    });
}

/// `panel`'s agent turned bracketed paste on, as a claude does once its
/// input is up: caucus writes it no text before.
pub(crate) fn input_up(mux: &mut Multiplexer, panel: PanelId) {
    let p = mux.panels.iter_mut().find(|p| p.id == panel).unwrap();
    p.grid.advance(b"\x1b[?2004h");
}

/// Put `panel` on a sub-host link that never comes up, so none of its output
/// can reach main.
pub(crate) fn cut_feed(mux: &mut Multiplexer, panel: PanelId, tmp: &TempDir) {
    use crate::host::{HostLink, Transport};
    let (signals, _) = tokio::sync::mpsc::unbounded_channel();
    let socket = Transport::Socket(tmp.path().join("no-daemon.sock"));
    let link = HostLink::connect(
        "box",
        mux.session.id,
        socket,
        signals,
        Default::default(),
        None,
    );
    let cat = crate::pty::PtyCommand::new("/bin/cat");
    let remote = link.spawn(panel, &cat, 80, 24, None).unwrap();
    assert!(!link.connected());
    let p = mux.panels.iter_mut().find(|p| p.id == panel).unwrap();
    p.pty = crate::pty::Pty::Remote(remote);
}

/// Write a project `roles.toml` declaring the closed role set `main` +
/// `bl-daq` (`bl-daq` pinned to `sonnet`), before [`mux`] loads it.
pub(crate) fn write_closed_roles(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join(".caucus")).unwrap();
    std::fs::write(
        dir.join(".caucus").join("roles.toml"),
        "closed = [\"main\", \"bl-daq\"]\n\
         [roles.bl-daq]\n\
         system_prompt_template = \"roles/worker.md\"\n\
         model = \"sonnet\"\n",
    )
    .unwrap();
}

/// Build a two-option menu with the given question, labels, and cursor.
pub(crate) fn menu_of(question: &str, labels: [&str; 2], cursor: usize) -> crate::term::Menu {
    crate::term::Menu {
        question: question.to_string(),
        options: labels
            .iter()
            .enumerate()
            .map(|(i, l)| crate::term::MenuOption {
                number: i + 1,
                label: l.to_string(),
            })
            .collect(),
        cursor,
    }
}

/// A server's word on whether a reply's line was written.
pub(crate) fn written(ok: bool) -> tokio::sync::oneshot::Receiver<bool> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(ok).unwrap();
    rx
}

/// The user types `x` into `panel`.
pub(crate) fn user_types(mux: &mut Multiplexer, panel: PanelId) {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    mux.focus.set_focus(Some(panel));
    mux.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
}
