//! Where caucus's Claude `Stop` hook lives, and how it is recognized inside a
//! `~/.claude/settings.json` value. The single owner of "where does the hook
//! script go", "is this string a caucus hook", and "is the caucus Stop hook
//! present" — shared by [`crate::init`] (install/migrate) and [`crate::doctor`]
//! (health check) so neither drifts back to a loose "mentions caucus" substring
//! match, nor re-invents the script's location.
//!
//! A loose `s.contains("caucus")` over the whole `hooks.Stop` subtree
//! false-positives on any string that merely mentions caucus (a comment, an
//! unrelated path, a differently-named tool). These predicates instead match
//! the *shape* of a caucus hook command, so a stale or unrelated hook is never
//! mistaken for caucus's own.

use std::path::{Path, PathBuf};

/// Basename of the machine-wide turn-signal hook script.
pub(crate) const GLOBAL_HOOK_FILENAME: &str = "caucus-turn-signal";

/// Every Claude Code hook event caucus installs, with the argument the shared
/// script is invoked with under that event (`hook_event_command`). One script
/// serves all of them: `Stop` passes no argument — the script defaults to
/// posting a `stop` turn signal, keeping its settings command byte-identical
/// to prior installs — while the lifecycle events name themselves, and
/// `caucus signal post` lifts the payload's own `trigger` / `source` field,
/// or the send ids in its `prompt`, from stdin. `PostCompact` + `SessionStart` exist because a
/// local slash command (`/compact`, `/clear`) runs no agent turn: no Stop hook
/// ever fires for it, so without them a panel given one wedges in `working`
/// forever. `UserPromptSubmit` reports each prompt claude takes, the turns a
/// panel's `\r`s cannot tell apart.
///
/// This list is the whole truth about which caucus hooks belong in
/// `settings.json`: `init` prunes caucus-owned hooks under *every* event the
/// file carries, so an event dropped from here (e.g. the `PreCompact` entry an
/// unreleased build installed) is uninstalled on the next
/// `caucus init --install-hook` rather than left behind invoking the script
/// with an argument this binary no longer accepts.
pub(crate) const HOOK_EVENTS: &[(&str, Option<&str>)] = &[
    ("Stop", None),
    ("PostCompact", Some("post-compact")),
    ("SessionStart", Some("session-start")),
    ("UserPromptSubmit", Some("prompt-submit")),
];

/// The `settings.json` hook command for one installed event: the script path,
/// plus the event's argument when it has one.
pub(crate) fn hook_event_command(script: &Path, arg: Option<&str>) -> String {
    match arg {
        Some(arg) => format!("{} {arg}", script.display()),
        None => script.display().to_string(),
    }
}

/// Absolute path of the turn-signal hook script, under a `~/.claude` directory.
///
/// The Stop hook is installed **globally** (`~/.claude/settings.json`), so its
/// command must resolve in *every* Claude Code session on this machine — in any
/// project, at any time. The script therefore lives at one project-independent
/// path, and its body is project-independent too: it reads `CAUCUS_SOCK` from
/// the panel's environment and no-ops when unset.
///
/// Earlier versions wrote it to `<repo>/.caucus/bin/turn-signal` and pointed the
/// global hook at that absolute path. That made a global hook's validity depend
/// on one project's `.caucus/` still existing: deleting that project — or
/// merely running `caucus init` in a second one — left every Claude Code
/// session on the machine running a Stop hook that exited 127, so no panel
/// anywhere ever signalled and no round ever settled.
pub(crate) fn hook_script_path(claude_dir: &Path) -> PathBuf {
    claude_dir.join("hooks").join(GLOBAL_HOOK_FILENAME)
}

/// The line a turn-signal script declares its version on, followed by it.
const SCRIPT_VERSION_LINE: &str = "# caucus-turn-signal v";

/// The version `script` declares; none for a script from before versions.
pub(crate) fn script_version(script: &str) -> Option<u32> {
    script
        .lines()
        .find_map(|line| line.strip_prefix(SCRIPT_VERSION_LINE)?.trim().parse().ok())
}

/// Why the turn-signal script at `script` does not serve this caucus: it is
/// missing, not executable, or older than
/// [`TURN_SIGNAL_MIN`](crate::init::TURN_SIGNAL_MIN). Any version since
/// serves, another build's included.
pub(crate) fn script_unusable(script: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let runnable =
        std::fs::metadata(script).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if !runnable {
        return Some("is missing or not executable".into());
    }
    let min = crate::init::TURN_SIGNAL_MIN;
    match std::fs::read_to_string(script)
        .ok()
        .as_deref()
        .and_then(script_version)
    {
        Some(version) if version >= min => None,
        Some(version) => Some(format!(
            "is v{version}, older than the v{min} this caucus needs"
        )),
        None => Some(format!(
            "declares no version, older than the v{min} this caucus needs"
        )),
    }
}

/// Whether caucus's hooks are installed under `claude_dir`: the turn-signal
/// script there serves this caucus ([`script_unusable`]), and
/// `settings.json` runs it for every event of [`HOOK_EVENTS`]. A claude panel
/// is started only where they are, so its hooks report its submits, turns and
/// local commands from its first byte; `Err` says what is missing. Nothing
/// here writes: `caucus init --install-hook` writes this build's script, and
/// a sub-host's bridge writes it, on each connect, only where it would not
/// serve ([`HookScript::KeepCompatible`](crate::init::HookScript)).
pub(crate) fn check_installed(claude_dir: &Path) -> Result<(), String> {
    const FIX: &str = "run `caucus init --install-hook`";
    let script = hook_script_path(claude_dir);
    if let Some(why) = script_unusable(&script) {
        return Err(format!(
            "the turn-signal hook script {} {why}; {FIX}",
            script.display()
        ));
    }
    let script = script.canonicalize().unwrap_or(script);
    let path = claude_dir.join("settings.json");
    let settings: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .ok_or_else(|| format!("{} is missing or not JSON; {FIX}", path.display()))?;
    let missing: Vec<&str> = HOOK_EVENTS
        .iter()
        .filter(|(event, arg)| {
            !current_hook_present(&settings, event, &hook_event_command(&script, *arg))
        })
        .map(|(event, _)| *event)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} runs no current caucus hook for {}; {FIX}",
            path.display(),
            missing.join(", ")
        ))
    }
}

/// This user's `~/.claude`, where Claude Code reads its settings.
pub(crate) fn home_claude_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude"))
}

/// Whether a Stop-hook `command` belongs to caucus: it runs caucus's hook script
/// (the current global one, or a legacy per-project `.../.caucus/bin/...`) or a
/// caucus signal subcommand. This is caucus-specific — it does *not* match an
/// unrelated command that merely has "caucus" somewhere in its path — so
/// migration prunes only caucus's own hooks and leaves third-party Stop hooks
/// alone.
pub(crate) fn is_caucus_hook_command(cmd: &str) -> bool {
    cmd.contains(GLOBAL_HOOK_FILENAME)
        || cmd.contains("/.caucus/bin/")
        || cmd.contains("caucus signal post")
        || cmd.contains("caucus sentinel")
}

/// Whether the *current* caucus hook command for `event` (exact string) is
/// already wired into `settings.hooks.<event>`. Exact-match, not a loose
/// "mentions caucus" — so a stale caucus hook never masquerades as the current
/// one (the bug that blocked migration off `sentinel-stop`).
pub(crate) fn current_hook_present(
    settings: &serde_json::Value,
    event: &str,
    hook_command: &str,
) -> bool {
    event_strings(settings, event)
        .into_iter()
        .any(|s| s == hook_command)
}

/// Every caucus hook command string under `settings.hooks.<event>`, in
/// document order — any command that [`is_caucus_hook_command`], and not an
/// unrelated command that merely mentions "caucus". Empty means no caucus
/// hook is installed for that event. `caucus doctor` verifies each one
/// actually runs on *this* machine: a synced `~/.claude/settings.json` can
/// carry another machine's absolute `turn-signal` path, which passes a
/// presence check while every signal silently dies.
pub(crate) fn caucus_hook_commands(settings: &serde_json::Value, event: &str) -> Vec<String> {
    event_strings(settings, event)
        .into_iter()
        .filter(|s| is_caucus_hook_command(s))
        .map(str::to_string)
        .collect()
}

/// Every string under `settings.hooks.<event>`, gathered recursively so
/// command strings are found regardless of the exact nesting Claude uses
/// (matcher group → `hooks` → `command`).
fn event_strings<'a>(settings: &'a serde_json::Value, event: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    if let Some(node) = settings.get("hooks").and_then(|h| h.get(event)) {
        collect_strings(node, &mut out);
    }
    out
}

/// Recursively push every string value in `v` onto `out`.
fn collect_strings<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match v {
        serde_json::Value::String(s) => out.push(s),
        serde_json::Value::Array(items) => items.iter().for_each(|i| collect_strings(i, out)),
        serde_json::Value::Object(map) => map.values().for_each(|i| collect_strings(i, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hooks count as installed only when the script runs and every hook
    /// event runs its current command: a missing script, a settings file
    /// without hooks, and one a hook event is missing from are each refused.
    #[test]
    fn check_installed_needs_the_script_and_every_event() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("claude");
        let err = check_installed(&dir).unwrap_err();
        assert!(err.contains("missing or not executable"), "{err}");

        crate::init::install_claude_hook(&dir, crate::init::HookScript::Replace).unwrap();
        assert_eq!(check_installed(&dir), Ok(()));

        let path = dir.join("settings.json");
        let mut settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        settings["hooks"]
            .as_object_mut()
            .unwrap()
            .remove("UserPromptSubmit");
        std::fs::write(&path, settings.to_string()).unwrap();
        let err = check_installed(&dir).unwrap_err();
        assert!(err.contains("UserPromptSubmit"), "{err}");
        assert!(!err.contains("Stop"), "{err}");

        std::fs::write(&path, "{").unwrap();
        let err = check_installed(&dir).unwrap_err();
        assert!(err.contains("not JSON"), "{err}");
    }

    /// A script serves this caucus by the version it declares: one newer,
    /// another build's, is accepted, and a bridge's install keeps it; one
    /// older or declaring none is refused with the fix and left as it was by
    /// the check, and a bridge's install writes this build's over it, as
    /// `caucus init --install-hook` does over any.
    #[test]
    fn a_hook_script_serves_by_the_version_it_declares() {
        use crate::init::{HookScript, TURN_SIGNAL_MIN, TURN_SIGNAL_SCRIPT, install_claude_hook};
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("claude");
        install_claude_hook(&dir, HookScript::Replace).unwrap();
        assert!(script_version(TURN_SIGNAL_SCRIPT) >= Some(TURN_SIGNAL_MIN));
        let script = hook_script_path(&dir);
        let read = || std::fs::read_to_string(&script).unwrap();
        let declaring = |v: u32| format!("#!/bin/sh\n# caucus-turn-signal v{v}\nexit 0\n");

        let newer = declaring(TURN_SIGNAL_MIN + 1);
        std::fs::write(&script, &newer).unwrap();
        assert_eq!(check_installed(&dir), Ok(()));
        install_claude_hook(&dir, HookScript::KeepCompatible).unwrap();
        assert_eq!(read(), newer);

        let unversioned = "#!/bin/sh\nexec caucus signal post --kind \"${1:-stop}\"\n";
        for old in [declaring(TURN_SIGNAL_MIN - 1), unversioned.to_string()] {
            std::fs::write(&script, &old).unwrap();
            let err = check_installed(&dir).unwrap_err();
            assert!(
                err.contains(&format!(
                    "older than the v{TURN_SIGNAL_MIN} this caucus needs"
                )),
                "{err}"
            );
            assert!(err.contains("run `caucus init --install-hook`"), "{err}");
            assert_eq!(read(), old);
            install_claude_hook(&dir, HookScript::KeepCompatible).unwrap();
            assert_eq!(read(), TURN_SIGNAL_SCRIPT);
        }

        std::fs::write(&script, &newer).unwrap();
        install_claude_hook(&dir, HookScript::Replace).unwrap();
        assert_eq!(read(), TURN_SIGNAL_SCRIPT);
    }

    /// The current, machine-wide hook script.
    const GLOBAL_HOOK_SCRIPT: &str = "/home/me/.claude/hooks/caucus-turn-signal";
    /// A legacy per-project hook script (pre-migration).
    const TURN_SIGNAL: &str = "/abs/repo/.caucus/bin/turn-signal";
    const SENTINEL_STOP: &str = "/abs/repo/.caucus/bin/sentinel-stop";
    const THIRD_PARTY: &str = "/Users/me/codes/claude-config/hooks/no-deferral-guard.py";

    #[test]
    fn current_hook_present_is_exact_match_not_substring() {
        // The current hook is wired → present.
        let with = serde_json::json!({
            "hooks": { "Stop": [{ "hooks": [{ "command": TURN_SIGNAL }] }] }
        });
        assert!(current_hook_present(&with, "Stop", TURN_SIGNAL));
        let without = serde_json::json!({ "hooks": { "Stop": [] } });
        assert!(!current_hook_present(&without, "Stop", TURN_SIGNAL));
        // A *stale* caucus hook must NOT count as the current one — this exact
        // confusion (any "caucus" mention satisfies the check) is the bug that
        // blocked migration off sentinel-stop.
        let stale = serde_json::json!({
            "hooks": { "Stop": [{ "hooks": [{ "command": SENTINEL_STOP }] }] }
        });
        assert!(!current_hook_present(&stale, "Stop", TURN_SIGNAL));
        // Presence is per-event: a command wired under Stop says nothing about
        // PostCompact — each installed event is checked under its own key.
        assert!(!current_hook_present(&with, "PostCompact", TURN_SIGNAL));
    }

    #[test]
    fn caucus_hook_commands_extracts_only_caucus_commands() {
        let settings = serde_json::json!({
            "hooks": { "Stop": [
                { "hooks": [{ "command": THIRD_PARTY }, { "command": TURN_SIGNAL }] },
            ] }
        });
        assert_eq!(caucus_hook_commands(&settings, "Stop"), vec![TURN_SIGNAL]);
        assert!(caucus_hook_commands(&serde_json::json!({}), "Stop").is_empty());
    }

    /// One script serves every installed event: the per-event command is the
    /// script path plus the event's argument, `Stop`'s stays the bare path
    /// (byte-identical to prior installs), and each is recognized as a caucus
    /// hook command.
    #[test]
    fn hook_event_command_appends_the_event_argument() {
        let script = Path::new(GLOBAL_HOOK_SCRIPT);
        let by_event: Vec<(&str, String)> = HOOK_EVENTS
            .iter()
            .map(|(event, arg)| (*event, hook_event_command(script, *arg)))
            .collect();
        assert_eq!(
            by_event,
            vec![
                ("Stop", GLOBAL_HOOK_SCRIPT.to_string()),
                ("PostCompact", format!("{GLOBAL_HOOK_SCRIPT} post-compact")),
                (
                    "SessionStart",
                    format!("{GLOBAL_HOOK_SCRIPT} session-start")
                ),
                (
                    "UserPromptSubmit",
                    format!("{GLOBAL_HOOK_SCRIPT} prompt-submit")
                ),
            ]
        );
        for (_, cmd) in by_event {
            assert!(
                is_caucus_hook_command(&cmd),
                "{cmd} must be recognized as caucus's own"
            );
        }
    }

    #[test]
    fn hook_script_path_is_project_independent() {
        let path = hook_script_path(Path::new("/home/me/.claude"));
        assert_eq!(
            path,
            PathBuf::from("/home/me/.claude/hooks/caucus-turn-signal")
        );
        // Nothing about it names a project — that was the whole defect.
        assert!(!path.to_string_lossy().contains("/.caucus/"));
        assert!(is_caucus_hook_command(&path.display().to_string()));
    }

    #[test]
    fn is_caucus_hook_command_matches_caucus_only() {
        assert!(is_caucus_hook_command(GLOBAL_HOOK_SCRIPT));
        // A legacy per-project hook is still recognized, so it gets pruned
        // rather than left stacked alongside the new global one.
        assert!(is_caucus_hook_command(TURN_SIGNAL));
        assert!(is_caucus_hook_command(SENTINEL_STOP));
        assert!(is_caucus_hook_command("caucus signal post --kind stop"));
        assert!(is_caucus_hook_command("/usr/bin/caucus sentinel write"));
        // A third-party Stop hook must not be mistaken for caucus's own.
        assert!(!is_caucus_hook_command(THIRD_PARTY));
        assert!(!is_caucus_hook_command("/usr/bin/true"));
    }

    #[test]
    fn caucus_hook_commands_matches_exact_family_not_substring() {
        // The current hook → found.
        let with = serde_json::json!({
            "hooks": { "Stop": [{ "hooks": [{ "command": TURN_SIGNAL }] }] }
        });
        assert_eq!(caucus_hook_commands(&with, "Stop"), vec![TURN_SIGNAL]);
        // A stale caucus hook still counts (it is caucus's own).
        let stale = serde_json::json!({
            "hooks": { "Stop": [{ "hooks": [{ "command": SENTINEL_STOP }] }] }
        });
        assert_eq!(caucus_hook_commands(&stale, "Stop"), vec![SENTINEL_STOP]);
        // No hooks at all → not installed.
        assert!(caucus_hook_commands(&serde_json::json!({}), "Stop").is_empty());
        assert!(
            caucus_hook_commands(&serde_json::json!({ "hooks": { "Stop": [] } }), "Stop")
                .is_empty()
        );
        // The false-OK this guards: a Stop hook whose only command merely
        // *mentions* "caucus" but is not a caucus hook command must NOT be
        // reported installed (the loose-substring bug).
        let unrelated = serde_json::json!({
            "hooks": { "Stop": [{ "hooks": [{
                "command": "/opt/caucus-themed-other-tool/run.sh"
            }] }] }
        });
        assert!(
            caucus_hook_commands(&unrelated, "Stop").is_empty(),
            "a non-caucus command that mentions 'caucus' must not count as installed"
        );
    }
}
