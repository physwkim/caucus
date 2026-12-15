//! Whether a claude caucus starts proves its hook signals (`docs/design.md`
//! §7.10). A claude panel runs only where it does: the `claude` on `PATH`
//! sets `CLAUDE_PID` for its hooks, and the launched claude reads, as its
//! hooks will read it, as started by no claude. Neither check blocks an
//! event loop: the version is probed on a worker thread, and so is the read.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::signal::StartedBy;
use crate::signal::post::claude_of;

/// The oldest Claude Code known to set `CLAUDE_PID` for its hooks.
const CLAUDE_PID_SINCE: [u32; 3] = [2, 1, 246];

const VERSION_PROBE_LIMIT: Duration = Duration::from_secs(10);

/// How long a launched claude's birth environment may stay unreadable.
const READ_LIMIT: Duration = Duration::from_secs(2);

type Probe = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// What a machine knows about the claudes it starts.
pub(crate) struct ClaudeProof {
    pub(crate) version: ClaudeVersion,
    read: fn(u32) -> Result<(), String>,
}

impl ClaudeProof {
    /// Probes the `claude` on `PATH` when first asked.
    pub(crate) fn new() -> Self {
        Self {
            version: ClaudeVersion::new(Arc::new(probe_claude_version)),
            read: read_launched,
        }
    }

    /// Read the claude `pid` just launched, on a worker thread.
    pub(crate) fn read_off_loop(&self, pid: u32) -> mpsc::Receiver<Result<(), String>> {
        let (tx, rx) = mpsc::channel();
        let read = self.read;
        std::thread::spawn(move || {
            let _ = tx.send(read(pid));
        });
        rx
    }

    /// Read the claude `pid` just launched, here: only where no event loop
    /// runs yet.
    pub(crate) fn read_here(&self, pid: u32) -> Result<(), String> {
        (self.read)(pid)
    }

    /// A version already proven, and the real read.
    #[cfg(test)]
    pub(crate) fn proven() -> Self {
        Self {
            version: ClaudeVersion {
                state: State::Proven,
                probe: Arc::new(|| Ok(())),
            },
            read: read_launched,
        }
    }

    /// A version that `probe` decides, and a read that `read` decides.
    #[cfg(test)]
    pub(crate) fn scripted(
        probe: impl Fn() -> Result<(), String> + Send + Sync + 'static,
        read: fn(u32) -> Result<(), String>,
    ) -> Self {
        Self {
            version: ClaudeVersion::new(Arc::new(probe)),
            read,
        }
    }
}

/// The verdict on the `claude` on `PATH`. Only a pass is kept: a failure is
/// told to every spawn that waited on that probe, and the next claude spawn
/// probes again.
pub(crate) struct ClaudeVersion {
    state: State,
    probe: Probe,
}

enum State {
    Unasked,
    Probing(mpsc::Receiver<Result<(), String>>),
    Failed(String),
    Proven,
}

impl ClaudeVersion {
    fn new(probe: Probe) -> Self {
        Self {
            state: State::Unasked,
            probe,
        }
    }

    /// Start a probe unless one runs or one passed.
    pub(crate) fn ask(&mut self) {
        if matches!(self.state, State::Unasked | State::Failed(_)) {
            let (tx, rx) = mpsc::channel();
            let probe = Arc::clone(&self.probe);
            std::thread::spawn(move || {
                let _ = tx.send(probe());
            });
            self.state = State::Probing(rx);
        }
    }

    /// The verdict, asking for one first if none was; `None` while the
    /// probe runs.
    pub(crate) fn verdict(&mut self) -> Option<Result<(), String>> {
        if let State::Unasked = self.state {
            self.ask();
        }
        self.settle();
        match &self.state {
            State::Proven => Some(Ok(())),
            State::Failed(why) => Some(Err(why.clone())),
            State::Unasked | State::Probing(_) => None,
        }
    }

    /// The verdict, waited for: only where no event loop runs yet. A failed
    /// one is probed again.
    pub(crate) fn wait(&mut self) -> Result<(), String> {
        self.ask();
        if let State::Probing(rx) = &self.state {
            self.state = answered(rx.recv().map_err(|_| ()));
        }
        self.verdict().unwrap_or_else(|| Err(NOT_YET_KNOWN.into()))
    }

    pub(crate) fn proven(&self) -> bool {
        matches!(self.state, State::Proven)
    }

    /// What a welcome says of it; asks nothing.
    pub(crate) fn known(&mut self) -> Result<(), String> {
        self.settle();
        match &self.state {
            State::Proven => Ok(()),
            State::Failed(why) => Err(why.clone()),
            State::Unasked | State::Probing(_) => Err(NOT_YET_KNOWN.into()),
        }
    }

    fn settle(&mut self) {
        if let State::Probing(rx) = &self.state {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {}
                Ok(answer) => self.state = answered(Ok(answer)),
                Err(mpsc::TryRecvError::Disconnected) => self.state = answered(Err(())),
            }
        }
    }
}

const NOT_YET_KNOWN: &str = "not yet known";

fn answered(answer: Result<Result<(), String>, ()>) -> State {
    match answer {
        Ok(Ok(())) => State::Proven,
        Ok(Err(why)) => State::Failed(why),
        Err(()) => State::Failed("the claude version probe ended without an answer".into()),
    }
}

fn probe_claude_version() -> Result<(), String> {
    claude_sets_pid(&claude_version()?)
}

/// Whether `claude --version`'s answer names a Claude Code that sets
/// `CLAUDE_PID`.
fn claude_sets_pid(answer: &str) -> Result<(), String> {
    let version = answer.split_whitespace().find_map(|word| {
        let release = word.split('-').next()?;
        let parts: Vec<u32> = release
            .split('.')
            .map(|n| n.parse().ok())
            .collect::<Option<_>>()?;
        (parts.len() == 3).then_some(parts)
    });
    let since = CLAUDE_PID_SINCE.map(|n| n.to_string()).join(".");
    match version {
        Some(v) if v.as_slice() >= CLAUDE_PID_SINCE.as_slice() => Ok(()),
        Some(v) => Err(format!(
            "claude {} predates {since}, the first to set CLAUDE_PID: update claude to ≥{since}",
            v.iter().map(u32::to_string).collect::<Vec<_>>().join("."),
        )),
        None => Err(format!("cannot read a claude version from {answer:?}")),
    }
}

fn claude_version() -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new("claude")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("cannot run claude --version: {err}"))?;
    let deadline = Instant::now() + VERSION_PROBE_LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => return Err(format!("claude --version failed: {status}")),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("claude --version did not answer".into());
            }
        }
    }
    let mut answer = String::new();
    child
        .stdout
        .take()
        .map(|mut out| out.read_to_string(&mut answer))
        .transpose()
        .map_err(|err| format!("cannot read claude --version: {err}"))?;
    Ok(answer)
}

/// Whether the claude `pid`, launched, reads as its hooks will read it
/// ([`claude_of`]): started by no claude.
fn read_launched(pid: u32) -> Result<(), String> {
    let deadline = Instant::now() + READ_LIMIT;
    loop {
        let why = match claude_of(pid).started_by {
            Some(StartedBy::NoClaude) => return Ok(()),
            Some(StartedBy::Claude(parent)) => {
                format!("it was born with CLAUDE_PID={parent}, as a claude's child")
            }
            None => "this OS's birth-env read failed for claude".to_owned(),
        };
        if Instant::now() >= deadline {
            return Err(why);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_a_claude_that_sets_its_pid_proves_its_hooks() {
        for (answer, proves) in [
            ("2.1.246 (Claude Code)\n", true),
            ("2.1.334 (Claude Code)", true),
            ("2.2.0", true),
            ("2.1.300-rc.1 (Claude Code)", true),
            ("Update available!\n2.1.250 (Claude Code)", true),
            ("2.1.245 (Claude Code)", false),
            ("2.1.245-beta.2", false),
            ("1.9.999", false),
            ("Claude Code", false),
            ("", false),
        ] {
            assert_eq!(claude_sets_pid(answer).is_ok(), proves, "{answer:?}");
        }
        assert!(
            claude_sets_pid("2.1.200")
                .unwrap_err()
                .contains("update claude to ≥2.1.246")
        );
    }

    /// The read is the hook's: a process born with no environment, or with a
    /// claude's `CLAUDE_PID`, is refused; one born without it passes.
    #[test]
    fn a_launched_claude_is_read_as_its_hooks_read_it() {
        let born = |env: &[(&str, &str)], clear: bool| {
            let mut cmd = std::process::Command::new("/bin/sleep");
            cmd.arg("30").env_remove("CLAUDE_PID");
            if clear {
                cmd.env_clear();
            }
            cmd.envs(env.iter().copied());
            cmd.spawn().unwrap()
        };
        let mut children = [
            born(&[], false),
            born(&[("CLAUDE_PID", "4242")], false),
            born(&[], true),
        ];
        let read = children.each_ref().map(|child| read_launched(child.id()));
        for child in &mut children {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(read[0], Ok(()));
        assert!(read[1].as_ref().unwrap_err().contains("CLAUDE_PID=4242"));
        assert_eq!(
            read[2],
            Err("this OS's birth-env read failed for claude".into())
        );
    }

    /// A failed probe is not kept: the next ask probes again, and a pass is
    /// kept for good.
    #[test]
    fn only_a_passed_version_probe_is_kept() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let mut version =
            ClaudeVersion::new(Arc::new(|| match CALLS.fetch_add(1, Ordering::SeqCst) {
                0 => Err("claude --version did not answer".into()),
                _ => Ok(()),
            }));
        assert_eq!(version.known(), Err("not yet known".into()));
        assert_eq!(CALLS.load(Ordering::SeqCst), 0, "a welcome asks nothing");
        assert_eq!(
            version.wait(),
            Err("claude --version did not answer".into())
        );
        assert_eq!(
            version.verdict(),
            Some(Err("claude --version did not answer".into()))
        );
        version.ask();
        assert_eq!(version.wait(), Ok(()));
        version.ask();
        assert_eq!(version.wait(), Ok(()));
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
    }
}
