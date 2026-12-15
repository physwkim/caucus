//! Commands run to their end, output and all, within one wait.

use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// Run `command` to its end and read its output, or give up once `wait` has
/// passed. The wait covers the reads: a process the command leaves behind
/// holding its output open cannot stretch it, and the thread reading that
/// output is left to end with that process.
pub(crate) fn output_within(command: &mut Command, wait: Duration) -> Result<Output, String> {
    let deadline = Instant::now() + wait;
    let program = command.get_program().to_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program:?}: {e}"))?;
    let stdout = child.stdout.take().map(read_apart);
    let stderr = child.stderr.take().map(read_apart);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program:?} gave no answer within {wait:?}"));
            }
            Err(e) => return Err(format!("cannot wait for {program:?}: {e}")),
        }
    };
    let kept = || {
        format!("{program:?} ended, but a process it started kept its output open past {wait:?}")
    };
    Ok(Output {
        status,
        stdout: read_back(stdout, deadline).ok_or_else(kept)?,
        stderr: read_back(stderr, deadline).ok_or_else(kept)?,
    })
}

/// Read a child's `pipe` to its end on a thread of its own, so the child
/// never stalls on a full pipe while it is waited for.
pub(crate) fn read_apart(mut pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (read, out) = mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = pipe.read_to_end(&mut all);
        let _ = read.send(all);
    });
    out
}

/// What `pipe` read, if its whole output came by `deadline`.
pub(crate) fn read_back(pipe: Option<Receiver<Vec<u8>>>, deadline: Instant) -> Option<Vec<u8>> {
    match pipe {
        Some(pipe) => pipe
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok(),
        None => Some(Vec::new()),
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

    /// A command that ends leaving a process holding only its stderr, as an
    /// ssh that starts a shared connection's master does, ends at its wait.
    #[test]
    fn a_command_whose_stderr_outlives_it_ends_at_its_wait() {
        let started = Instant::now();
        let out = output_within(
            Command::new("sh").args(["-c", "echo report; sleep 3 >/dev/null &"]),
            Duration::from_millis(300),
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(out.is_err_and(|e| e.contains("kept its output open")));
    }
}
