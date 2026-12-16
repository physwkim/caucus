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
/// config in the temp dir, where caucus's hooks are installed.
pub(crate) fn mux(tmp: &TempDir) -> Multiplexer {
    mux_and_control(tmp).0
}

/// [`mux`], and the control server whose calls it drains.
pub(crate) fn mux_and_control(
    tmp: &TempDir,
) -> (Multiplexer, crate::mcp::control_server::ControlServer) {
    let session = Session::new("test", tmp.path().to_path_buf());
    let config = Config::load(tmp.path()).unwrap();
    let (mut mux, _signal, control) =
        Multiplexer::new(session, config, area(), 'a', LaunchMode::Fresh).unwrap();
    let claude_dir = tmp.path().join(".claude-config");
    crate::init::install_claude_hook(&claude_dir, crate::init::HookScript::Replace).unwrap();
    mux.claude_dir = Some(claude_dir);
    (mux, control)
}

/// Make `mux`'s main worker one whose claude was left untracked.
pub(crate) fn untracked_main(mux: &mut Multiplexer) {
    let main = PanelId::new();
    let manifest = crate::agent::manifest::AgentManifest::new(
        mux.session.id,
        main,
        "main",
        "main-1",
        crate::role::spec::AgentCli::Claude,
        None,
    );
    mux.manifests.insert(main, manifest);
    mux.main_panel_id = Some(main);
    mux.attribution
        .insert(main, crate::session::record::Attribution::Untracked);
}

/// Point `mux`'s claude panels at a Claude Code config without caucus's
/// hooks.
pub(crate) fn without_claude_hooks(mux: &mut Multiplexer, tmp: &TempDir) {
    mux.claude_dir = Some(tmp.path().join("bare-claude-config"));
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
