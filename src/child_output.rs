//! Commands run to their end within one wait, their output read as it comes.

use std::fmt;
use std::io::{ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// How long a wait goes between looks at whether the command has exited.
const LOOK_EVERY: Duration = Duration::from_millis(10);

/// How long the pipes of a command that has ended get to close before what
/// it wrote is taken.
pub(crate) const CLOSE_GRACE: Duration = Duration::from_millis(200);

/// Run `command` in a process group of its own, its stdout and stderr read
/// as they come ([`Pipes`]). Once it exits, its pipes get [`CLOSE_GRACE`] to
/// close; then its group is killed, so nothing it started outlives it
/// holding them, and its status comes back with what it wrote. If it has not
/// exited within `wait`, its group is killed and the error carries what it
/// wrote by then.
pub(crate) fn output_within(command: &mut Command, wait: Duration) -> Result<Output, Unanswered> {
    let deadline = Instant::now() + wait;
    let program = command.get_program().to_owned();
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Unanswered {
            why: format!("cannot run {program:?}: {e}"),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })?;
    let pipes = Pipes::read(&mut child);
    let exited = loop {
        if has_exited(&child) {
            break true;
        }
        let now = Instant::now();
        if now >= deadline {
            break false;
        }
        std::thread::sleep(LOOK_EVERY.min(deadline - now));
    };
    if exited {
        pipes.wait_closed(Instant::now() + CLOSE_GRACE);
    }
    // Its group's id is its own pid, which it keeps unreaped until after the
    // kill.
    // SAFETY: killpg takes any id; a group no longer there is ESRCH.
    unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    let status = child.wait();
    pipes.wait_closed(Instant::now() + CLOSE_GRACE);
    let (stdout, stderr) = pipes.into_bytes();
    let why = match status {
        Ok(status) if exited => {
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        Ok(_) => format!("{program:?} gave no answer within {wait:?}"),
        Err(e) => format!("cannot wait for {program:?}: {e}"),
    };
    Err(Unanswered {
        why,
        stdout,
        stderr,
    })
}

/// A command [`output_within`] gave up on, with what it wrote.
#[derive(Debug)]
pub(crate) struct Unanswered {
    pub(crate) why: String,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.why)?;
        let wrote = if self.stderr.is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        match String::from_utf8_lossy(wrote).trim().lines().last() {
            Some(line) => write!(f, "; it last wrote {line:?}"),
            None => Ok(()),
        }
    }
}

/// Whether `child` has exited, left unreaped.
fn has_exited(child: &Child) -> bool {
    // SAFETY: an all-zero `siginfo_t` is valid; `waitid` writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is valid for the call.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        // SAFETY: a `waitid` that found no exit leaves `si_pid` zero.
        unsafe { info.si_pid() != 0 }
    } else {
        std::io::Error::last_os_error().kind() != ErrorKind::Interrupted
    }
}

/// A child's stdout and stderr, each read on a thread of its own into a
/// buffer, so what it wrote is kept however it ends and it never blocks on
/// a full pipe.
pub(crate) struct Pipes {
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Disconnected once every reader has seen its pipe close.
    open: mpsc::Receiver<()>,
}

impl Pipes {
    /// Read the pipes `child` was given, taking them from it.
    pub(crate) fn read(child: &mut Child) -> Self {
        let (open_tx, open) = mpsc::channel();
        Self {
            stdout: read_into(child.stdout.take(), &open_tx),
            stderr: read_into(child.stderr.take(), &open_tx),
            open,
        }
    }

    /// Wait until both pipes have closed, or until `until`.
    pub(crate) fn wait_closed(&self, until: Instant) {
        let _ = self
            .open
            .recv_timeout(until.saturating_duration_since(Instant::now()));
    }

    /// What was read: stdout, then stderr.
    pub(crate) fn into_bytes(self) -> (Vec<u8>, Vec<u8>) {
        let take = |bytes: &Mutex<Vec<u8>>| {
            std::mem::take(&mut *bytes.lock().unwrap_or_else(PoisonError::into_inner))
        };
        (take(&self.stdout), take(&self.stderr))
    }
}

fn read_into(
    pipe: Option<impl Read + Send + 'static>,
    open: &mpsc::Sender<()>,
) -> Arc<Mutex<Vec<u8>>> {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut pipe) = pipe {
        let (bytes, open) = (Arc::clone(&bytes), open.clone());
        // Not started, the pipe closes with the closure and reads as closed.
        let _ = std::thread::Builder::new()
            .name("child-output".into())
            .spawn(move || {
                let _open = open;
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => bytes
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            });
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that has not exited by its wait is killed, and the error
    /// carries what it wrote by then.
    #[test]
    fn a_command_past_its_wait_is_killed_keeping_what_it_wrote() {
        let started = Instant::now();
        let err = output_within(
            Command::new("sh").args(["-c", "echo partial; echo half >&2; exec sleep 10"]),
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(err.why.contains("within"), "{err}");
        assert_eq!(
            (&err.stdout[..], &err.stderr[..]),
            (&b"partial\n"[..], &b"half\n"[..])
        );
        assert!(err.to_string().ends_with("it last wrote \"half\""), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// More output than a pipe holds is read as it comes, not taken for a
    /// command that never ends.
    #[test]
    fn a_command_writing_past_a_pipe_still_answers() {
        let out = output_within(
            Command::new("sh").args(["-c", "yes o | head -c 200000; yes e | head -c 200000 >&2"]),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!((out.stdout.len(), out.stderr.len()), (200_000, 200_000));
    }

    /// A command that exits leaving a process that holds its stdout and
    /// stderr, as a wrapper or an updater it starts may, answers a grace
    /// after its exit with all it wrote, and that process is killed.
    #[test]
    fn a_command_whose_output_outlives_it_answers_and_leaves_nothing_running() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pid_file = tmp.path().join("held");
        let started = Instant::now();
        let out = output_within(
            Command::new("sh").args([
                "-c",
                &format!(
                    "echo report; echo note >&2; sleep 30 & echo $! > {}",
                    pid_file.display()
                ),
            ]),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(out.status.success());
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"report\n"[..], &b"note\n"[..])
        );
        let held: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Killed, it is gone once its new parent reaps it.
        let deadline = Instant::now() + Duration::from_secs(2);
        // SAFETY: signal 0 only asks whether `held` is there.
        while unsafe { libc::kill(held, 0) } == 0 {
            assert!(Instant::now() < deadline, "what held its output runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
