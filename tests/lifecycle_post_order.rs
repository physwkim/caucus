//! A lifecycle hook returns only once caucus has its line, so the hook Claude
//! runs next (`SessionStart` after a `/clear`'s `SessionEnd`) posts after it.

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn a_session_end_hook_returns_after_caucus_reads_its_line() {
    // Under /tmp: beneath a macOS $TMPDIR the socket path runs past what a
    // socket address holds.
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("signal.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        // A server busy elsewhere when the line lands.
        std::thread::sleep(Duration::from_millis(300));
        let mut line = String::new();
        conn.read_to_string(&mut line).unwrap();
        (line, Instant::now())
    });

    let id = "00000000000000000000000000";
    let mut hook = Command::new(env!("CARGO_BIN_EXE_caucus"))
        .args(["signal", "post", "--kind", "session-end", "--sock"])
        .arg(&sock)
        .args(["--session", id, "--panel", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-a","reason":"clear"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let returned = Instant::now();

    let (line, read) = server.join().unwrap();
    assert!(line.contains("conv-a"), "{line}");
    assert!(
        returned >= read,
        "the hook returned before its line was read"
    );
}
