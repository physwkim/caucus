//! Whether a claude caucus starts proves its hook signals (`docs/design.md`
//! §7.10): the `claude` on `PATH` sets `CLAUDE_PID` for its hooks, and a
//! child born here as a panel's claude is reads, as its hooks read a claude,
//! as started by no claude. Proven before any event loop runs, once more if
//! that fails; a claude spawn only reads the verdict.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::signal::StartedBy;
use crate::signal::post::claude_of;

/// The oldest Claude Code known to set `CLAUDE_PID` for its hooks.
const CLAUDE_PID_SINCE: [u32; 3] = [2, 1, 246];

const VERSION_PROBE_LIMIT: Duration = Duration::from_secs(5);

/// How long a child's birth environment may stay unreadable.
const READ_LIMIT: Duration = Duration::from_secs(1);

/// The longest [`ClaudeProof::prove`] waits: two tries, each a version probe
/// and a read.
pub(crate) const PROVE_LIMIT: Duration =
    Duration::from_secs(2 * (VERSION_PROBE_LIMIT.as_secs() + READ_LIMIT.as_secs()));

/// How often [`ClaudeProof::refresh`] probes a failed verdict again.
const REPROBE_EVERY: Duration = Duration::from_secs(10);

/// A claude refused while the first proof runs off the loop.
const STILL_CHECKING: &str = "caucus is still checking claude; retry in a few seconds";

/// The verdict on the claudes this machine starts. A failed one starts a
/// re-probe off the loop when read, and only a passing re-probe replaces it.
pub(crate) struct ClaudeProof {
    verdict: Result<(), String>,
    probe: Option<Probe>,
    reprobed: Option<Instant>,
    /// A pass [`ClaudeProof::refresh`] has not yet told.
    untold: bool,
    prove: fn() -> Result<(), String>,
}

/// A proof running off the loop.
enum Probe {
    /// The first: its verdict, pass or fail, replaces [`STILL_CHECKING`].
    First(mpsc::Receiver<Result<(), String>>),
    /// A failed verdict's re-probe.
    Again(mpsc::Receiver<Result<(), String>>),
}

impl ClaudeProof {
    /// Prove it here, waiting up to [`VERSION_PROBE_LIMIT`] and
    /// [`READ_LIMIT`] for each of at most two tries: only before an event
    /// loop runs, where a failed verdict stops what starts.
    pub(crate) fn prove() -> Self {
        Self::proven_at_startup(prove_claude)
    }

    fn proven_at_startup(prove: fn() -> Result<(), String>) -> Self {
        Self::holding(tried_twice(prove), None, prove)
    }

    /// Prove it off the caller, as [`ClaudeProof::prove`] would here: a
    /// claude asked for meanwhile is refused with a word to retry.
    pub(crate) fn prove_in_background() -> Self {
        Self::proving_by(prove_claude)
    }

    fn proving_by(prove: fn() -> Result<(), String>) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(tried_twice(prove));
        });
        Self::holding(Err(STILL_CHECKING.into()), Some(Probe::First(rx)), prove)
    }

    /// Not yet proven: the first read refuses and starts a probe.
    pub(crate) fn unproven() -> Self {
        Self::holding(
            Err("caucus has not yet proven its claude".into()),
            None,
            prove_claude,
        )
    }

    #[cfg(test)]
    fn proven_by(prove: fn() -> Result<(), String>) -> Self {
        Self::holding(prove(), None, prove)
    }

    fn holding(
        verdict: Result<(), String>,
        probe: Option<Probe>,
        prove: fn() -> Result<(), String>,
    ) -> Self {
        Self {
            verdict,
            probe,
            reprobed: None,
            untold: false,
            prove,
        }
    }

    /// The verdict, never waited for.
    pub(crate) fn check(&mut self) -> Result<(), String> {
        self.settle();
        if self.verdict.is_err() && self.probe.is_none() {
            self.start_reprobe();
        }
        self.verdict.clone()
    }

    /// For a verdict others hold a copy of: a pass not yet told, which they
    /// must now be told. Meanwhile a failed verdict is probed again at most
    /// every [`REPROBE_EVERY`], so it passes once the claude is fixed even
    /// while nothing here asks.
    pub(crate) fn refresh(&mut self) -> Option<Result<(), String>> {
        self.settle();
        if std::mem::take(&mut self.untold) {
            return Some(self.verdict.clone());
        }
        if self.verdict.is_err()
            && self.probe.is_none()
            && self.reprobed.is_none_or(|at| at.elapsed() >= REPROBE_EVERY)
        {
            self.start_reprobe();
        }
        None
    }

    fn settle(&mut self) {
        let Some(probe) = &self.probe else {
            return;
        };
        let (Probe::First(rx) | Probe::Again(rx)) = probe;
        let verdict = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Ok(verdict) => verdict,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("caucus's claude proof ended without an answer".into())
            }
        };
        let first = matches!(probe, Probe::First(_));
        self.probe = None;
        if verdict.is_ok() {
            self.untold = true;
            self.verdict = verdict;
        } else if first {
            self.verdict = verdict;
        }
    }

    fn start_reprobe(&mut self) {
        let (tx, rx) = mpsc::channel();
        let prove = self.prove;
        std::thread::spawn(move || {
            let _ = tx.send(prove());
        });
        self.probe = Some(Probe::Again(rx));
        self.reprobed = Some(Instant::now());
    }

    #[cfg(test)]
    pub(crate) fn passed() -> Self {
        Self::proven_by(|| Ok(()))
    }

    /// Proven by `prove`, here and at every re-probe.
    #[cfg(test)]
    pub(crate) fn scripted(prove: fn() -> Result<(), String>) -> Self {
        Self::proven_by(prove)
    }
}

fn prove_claude() -> Result<(), String> {
    proof(claude_version, read_a_child)
}

fn tried_twice(prove: fn() -> Result<(), String>) -> Result<(), String> {
    prove().or_else(|first| prove().map_err(|again| format!("{first}; tried again: {again}")))
}

fn proof(
    version: impl FnOnce() -> Result<String, String>,
    read: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    claude_sets_pid(&version()?)?;
    read()
}

/// Whether `claude --version`'s answer names a Claude Code that sets
/// `CLAUDE_PID`.
fn claude_sets_pid(answer: &str) -> Result<(), String> {
    let Some(line) = answer.lines().find(|line| line.contains("(Claude Code)")) else {
        let first = answer.lines().next().unwrap_or_default();
        return Err(format!(
            "claude --version did not name Claude Code; it began {first:?}"
        ));
    };
    let named = line.split("(Claude Code)").next().unwrap_or_default();
    let version = named.split_whitespace().next_back().and_then(|word| {
        let (release, prerelease) = match word.split_once('-') {
            Some((release, _)) => (release, true),
            None => (word, false),
        };
        let parts: Vec<u32> = release
            .split('.')
            .map(|n| n.parse().ok())
            .collect::<Option<_>>()?;
        (parts.len() == 3).then_some((word, parts, prerelease))
    });
    let since = CLAUDE_PID_SINCE.map(|n| n.to_string()).join(".");
    match version {
        // A prerelease comes before its release.
        Some((_, v, prerelease))
            if v.as_slice() > CLAUDE_PID_SINCE.as_slice()
                || (v.as_slice() == CLAUDE_PID_SINCE.as_slice() && !prerelease) =>
        {
            Ok(())
        }
        Some((word, ..)) => Err(format!(
            "claude {word} predates {since}, the first to set CLAUDE_PID: update claude to ≥{since}"
        )),
        None => Err(format!("cannot read a claude version from {line:?}")),
    }
}

fn claude_version() -> Result<String, String> {
    version_of("claude", VERSION_PROBE_LIMIT)
}

/// What `program --version` writes, run and read within `limit`.
fn version_of(program: &str, limit: Duration) -> Result<String, String> {
    let out = crate::child_output::output_within(
        std::process::Command::new(program).arg("--version"),
        limit,
    )?;
    if !out.status.success() {
        return Err(format!("claude --version failed: {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether a child born as a panel's claude is, without `CLAUDE_PID`, reads
/// as its hooks read a claude ([`claude_of`]): started by no claude.
fn read_a_child() -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("sleep")
        .arg("10")
        .env_remove("CLAUDE_PID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("cannot start a child to read: {err}"))?;
    let read = read_born(child.id());
    let _ = child.kill();
    let _ = child.wait();
    read
}

fn read_born(pid: u32) -> Result<(), String> {
    let deadline = Instant::now() + READ_LIMIT;
    loop {
        let why = match claude_of(pid).started_by {
            Some(StartedBy::NoClaude) => return Ok(()),
            Some(StartedBy::Claude(parent)) => {
                format!("a child born without CLAUDE_PID read as born with CLAUDE_PID={parent}")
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn only_a_claude_that_sets_its_pid_proves_its_hooks() {
        for (answer, proves) in [
            ("2.1.246 (Claude Code)\n", true),
            ("2.1.334 (Claude Code)", true),
            ("2.2.0 (Claude Code)", true),
            ("2.1.300-rc.1 (Claude Code)", true),
            ("Update available!\n2.1.250 (Claude Code)", true),
            ("2.1.245 (Claude Code)", false),
            ("2.1.245-beta.2 (Claude Code)", false),
            ("2.1.246-rc.1 (Claude Code)", false),
            ("1.9.999 (Claude Code)", false),
            ("Claude Code", false),
            ("", false),
        ] {
            assert_eq!(claude_sets_pid(answer).is_ok(), proves, "{answer:?}");
        }
        assert!(
            claude_sets_pid("2.1.200 (Claude Code)")
                .unwrap_err()
                .contains("update claude to ≥2.1.246")
        );
    }

    /// The read is the hook's: a process born with no environment, or with a
    /// claude's `CLAUDE_PID`, is refused; one born without it passes, and so
    /// does the child the proof starts.
    #[test]
    fn a_child_is_read_as_its_hooks_read_a_claude() {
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
        let read = children.each_ref().map(|child| read_born(child.id()));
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
        assert_eq!(read_a_child(), Ok(()));
        assert_eq!(
            proof(
                || Ok("2.1.246 (Claude Code)".into()),
                || Err("unread".into())
            ),
            Err("unread".into())
        );
    }

    /// A fake `claude` that answers with `script`.
    fn fake_claude(dir: &tempfile::TempDir, script: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.path().join("claude");
        std::fs::write(&fake, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake.to_str().unwrap().to_owned()
    }

    /// A version probe ends within its limit even when `claude` exits
    /// leaving a process that keeps its output open; one whose output
    /// closes is read whole.
    #[test]
    fn a_version_probe_ends_on_time_though_a_child_keeps_its_output() {
        let tmp = tempfile::TempDir::new().unwrap();
        let held = fake_claude(&tmp, "echo '2.1.300 (Claude Code)'\nsleep 3 &");
        let started = Instant::now();
        let probed = version_of(&held, Duration::from_millis(300));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(
            probed
                .as_ref()
                .is_err_and(|why| why.contains("kept its output open past 300ms")),
            "{probed:?}"
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let closed = fake_claude(&tmp, "echo '2.1.300 (Claude Code)'");
        assert_eq!(
            version_of(&closed, Duration::from_secs(5)),
            Ok("2.1.300 (Claude Code)\n".into())
        );
    }

    /// A probe given up leaves nothing its `claude` started running, whether
    /// the wrapper exited leaving a child that holds its output or still
    /// runs.
    #[test]
    fn a_probe_whose_wrapper_leaves_a_child_leaves_nothing_running() {
        for wrapper_ends in ["", "exec sleep 31"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let pid_file = tmp.path().join("child");
            let fake = fake_claude(
                &tmp,
                &format!(
                    "echo '2.1.300 (Claude Code)'\nsleep 30 &\necho $! > {}\n{wrapper_ends}",
                    pid_file.display()
                ),
            );
            assert!(version_of(&fake, Duration::from_millis(300)).is_err());
            let child: libc::pid_t = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            // SAFETY: signal 0 only asks whether `child` is there.
            while unsafe { libc::kill(child, 0) } == 0 {
                assert!(
                    Instant::now() < deadline,
                    "{wrapper_ends:?}: its child still runs"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// The version is the one on the line naming Claude Code, never another
    /// number the output carries; output naming none is refused, quoting its
    /// first line.
    #[test]
    fn only_the_line_naming_claude_code_gives_its_version() {
        let tmp = tempfile::TempDir::new().unwrap();
        let noted = fake_claude(
            &tmp,
            "echo 'Update available: 2.1.300'\necho '2.1.200 (Claude Code)'",
        );
        let answer = version_of(&noted, Duration::from_secs(5)).unwrap();
        let why = claude_sets_pid(&answer).unwrap_err();
        assert!(why.starts_with("claude 2.1.200 predates"), "{why}");
        assert_eq!(
            claude_sets_pid("2.1.300\nnode v22.1.0\n"),
            Err("claude --version did not name Claude Code; it began \"2.1.300\"".into())
        );
    }

    /// A startup proof that fails is tried once more before it stands, and a
    /// second failure keeps both reasons.
    #[test]
    fn a_failed_startup_proof_is_tried_once_more() {
        static PASSING: AtomicUsize = AtomicUsize::new(0);
        let proof = ClaudeProof::proven_at_startup(|| {
            PASSING.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!((proof.verdict, PASSING.load(Ordering::SeqCst)), (Ok(()), 1));

        static FLAKY: AtomicUsize = AtomicUsize::new(0);
        let proof = ClaudeProof::proven_at_startup(|| match FLAKY.fetch_add(1, Ordering::SeqCst) {
            0 => Err("claude --version did not answer".into()),
            _ => Ok(()),
        });
        assert_eq!((proof.verdict, FLAKY.load(Ordering::SeqCst)), (Ok(()), 2));

        static BROKEN: AtomicUsize = AtomicUsize::new(0);
        let proof = ClaudeProof::proven_at_startup(|| {
            Err(format!("try {}", BROKEN.fetch_add(1, Ordering::SeqCst) + 1))
        });
        assert_eq!(proof.verdict, Err("try 1; tried again: try 2".into()));
        assert_eq!(BROKEN.load(Ordering::SeqCst), 2);
        assert!(proof.probe.is_none(), "a re-probe started before any loop");
    }

    /// A first proof run off the loop refuses a claude asked for meanwhile,
    /// at once and with a word to retry, and starts no other; its verdict,
    /// pass or fail, then stands as a startup proof's would.
    #[test]
    fn a_claude_asked_for_while_the_first_proof_runs_is_told_to_retry() {
        fn settled(proof: &mut ClaudeProof) -> Result<(), String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match proof.check() {
                    Err(why) if why == STILL_CHECKING => {}
                    verdict => return verdict,
                }
                assert!(Instant::now() < deadline, "never proven");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        static GO: AtomicBool = AtomicBool::new(false);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let mut proof = ClaudeProof::proving_by(|| {
            CALLS.fetch_add(1, Ordering::SeqCst);
            while !GO.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        });
        let asked = Instant::now();
        let retry = "caucus is still checking claude; retry in a few seconds";
        assert_eq!(proof.check(), Err(retry.into()));
        assert_eq!(proof.check(), Err(retry.into()));
        assert!(asked.elapsed() < Duration::from_millis(200), "waited");
        GO.store(true, Ordering::SeqCst);
        assert_eq!(settled(&mut proof), Ok(()));
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);

        static TRIES: AtomicUsize = AtomicUsize::new(0);
        let mut proof = ClaudeProof::proving_by(|| {
            Err(format!("try {}", TRIES.fetch_add(1, Ordering::SeqCst) + 1))
        });
        assert_eq!(settled(&mut proof), Err("try 1; tried again: try 2".into()));
    }

    /// A failed proof is read at once, never waited for: reading it starts a
    /// re-probe off the caller, a failed re-probe leaves it as it was, and a
    /// passing one replaces it for good.
    #[test]
    fn only_a_passing_reprobe_replaces_a_failed_proof() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let mut proof = ClaudeProof::scripted(|| match CALLS.fetch_add(1, Ordering::SeqCst) {
            0 => Err("first".into()),
            1 => {
                std::thread::sleep(Duration::from_millis(300));
                Err("second".into())
            }
            _ => Ok(()),
        });
        assert_eq!(proof.check(), Err("first".into()));
        let read = Instant::now();
        assert_eq!(proof.check(), Err("first".into()));
        assert!(read.elapsed() < Duration::from_millis(200), "waited");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match proof.check() {
                Ok(()) => break,
                Err(why) => assert_eq!(why, "first"),
            }
            assert!(Instant::now() < deadline, "never re-proven");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(proof.check(), Ok(()));
        assert_eq!(CALLS.load(Ordering::SeqCst), 3);
    }

    /// A failed verdict others copy is probed again every `REPROBE_EVERY`
    /// though nothing asks, and its pass is told once, whoever settled it.
    #[test]
    fn a_held_proof_is_reprobed_and_its_pass_told_once() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let mut proof = ClaudeProof::scripted(|| match CALLS.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => Err("old".into()),
            _ => Ok(()),
        });
        let settled = |proof: &mut ClaudeProof| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while proof.probe.is_some() {
                assert!(Instant::now() < deadline, "the re-probe never answered");
                std::thread::sleep(Duration::from_millis(5));
                proof.settle();
            }
        };
        assert_eq!(proof.refresh(), None);
        settled(&mut proof);
        assert_eq!(proof.refresh(), None);
        assert!(proof.probe.is_none(), "probed again too soon");

        proof.reprobed = proof.reprobed.map(|at| at - REPROBE_EVERY);
        assert_eq!(proof.refresh(), None);
        settled(&mut proof);
        assert_eq!(proof.check(), Ok(()));
        assert_eq!(proof.refresh(), Some(Ok(())));
        assert_eq!(proof.refresh(), None);
        assert_eq!(CALLS.load(Ordering::SeqCst), 3);
    }
}
