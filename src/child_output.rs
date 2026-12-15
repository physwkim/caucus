//! Commands run to their end within one wait, their output read as it comes.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long a wait goes between looks at whether the command has exited,
/// when a process it started keeps its output open.
const LOOK_EVERY: Duration = Duration::from_millis(20);

/// Run `command` and read its output until it has exited and closed its
/// stdout, or give up once `wait` has passed. Its stderr is what has come by
/// then: a process it started may hold that open for as long as it lives.
/// Given up, it is killed with every process it started in its own group,
/// so none is left to hold its output.
pub(crate) fn output_within(command: &mut Command, wait: Duration) -> Result<Output, String> {
    let deadline = Instant::now() + wait;
    let program = command.get_program().to_owned();
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program:?}: {e}"))?;
    let mut stdout = Drain::new(child.stdout.take());
    let mut stderr = Drain::new(child.stderr.take());
    loop {
        let exited = has_exited(&child);
        if exited && stdout.closed() {
            stderr.read_ready();
            let status = child
                .wait()
                .map_err(|e| format!("cannot wait for {program:?}: {e}"))?;
            return Ok(Output {
                status,
                stdout: stdout.into_bytes(),
                stderr: stderr.into_bytes(),
            });
        }
        let now = Instant::now();
        if now >= deadline {
            // Its group's id is its own pid, which it keeps unreaped until
            // after the kill.
            // SAFETY: killpg takes any id; a group no longer there is ESRCH.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            let _ = child.wait();
            return Err(if exited {
                format!(
                    "{program:?} exited, but a process it started kept its output open past \
                     {wait:?}"
                )
            } else {
                format!("{program:?} gave no answer within {wait:?}")
            });
        }
        read_until([&mut stdout, &mut stderr], deadline.min(now + LOOK_EVERY));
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

/// A child's pipe, read as far as it has been written and never waited on.
pub(crate) struct Drain {
    /// `None` once it has closed.
    pipe: Option<File>,
    bytes: Vec<u8>,
}

impl Drain {
    pub(crate) fn new(pipe: Option<impl Into<OwnedFd>>) -> Self {
        let pipe = pipe.map(|pipe| {
            let fd: OwnedFd = pipe.into();
            // SAFETY: `fd` is an open descriptor this owns.
            unsafe {
                let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            File::from(fd)
        });
        Self {
            pipe,
            bytes: Vec::new(),
        }
    }

    /// Take everything written so far.
    pub(crate) fn read_ready(&mut self) {
        let Some(pipe) = &mut self.pipe else {
            return;
        };
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.bytes.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(_) => break,
            }
        }
        self.pipe = None;
    }

    pub(crate) fn closed(&self) -> bool {
        self.pipe.is_none()
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Wait until one of `drains` has something to read, or until `until`, then
/// take what each has.
fn read_until(drains: [&mut Drain; 2], until: Instant) {
    let mut fds: Vec<libc::pollfd> = drains
        .iter()
        .filter_map(|drain| drain.pipe.as_ref())
        .map(|pipe| libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let left = until.saturating_duration_since(Instant::now());
    if fds.is_empty() {
        std::thread::sleep(left);
    } else {
        let ms = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `fds` is valid for `fds.len()` entries for the call.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    }
    for drain in drains {
        drain.read_ready();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_past_its_wait_is_killed() {
        let started = Instant::now();
        let out = output_within(Command::new("sleep").arg("10"), Duration::from_millis(100));
        assert!(out.is_err_and(|e| e.contains("within")));
        assert!(started.elapsed() < Duration::from_secs(5));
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

    /// A command that exits leaving a process holding only its stderr, as an
    /// ssh that starts a shared connection's master does, answers at once
    /// with its whole stdout and the stderr written so far.
    #[test]
    fn a_command_whose_stderr_outlives_it_answers_once_its_stdout_closes() {
        let started = Instant::now();
        let out = output_within(
            Command::new("sh").args(["-c", "echo report; echo note >&2; sleep 5 >/dev/null &"]),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"report\n"[..], &b"note\n"[..])
        );
    }
}
