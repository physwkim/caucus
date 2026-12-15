//! `caucus mcp-serve --control-sock <path> --caller <panel>` — the thin stdio
//! MCP server (`docs/design.md` §0 #4).
//!
//! This process is spawned by the main worker panel's agent (caucus passes it
//! an MCP config registering it — see [`crate::mcp::serve::mcp_config_json`]),
//! and makes its calls as that panel.
//! It exposes the caucus tools over stdio JSON-RPC and forwards each call
//! to the main `caucus` process over the control socket.
//!
//! It owns no panels and no PTYs — all state lives in the main process. This
//! keeps the main worker's MCP server crash-isolated from the multiplexer.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::control_client::ControlClient;
use super::jsonrpc::{McpDispatch, serve_stdio};
use super::protocol::MAX_WAIT_SECS;
use super::tool_catalogue;
use crate::session::id::PanelId;

/// The per-call timeout caucus registers with the main worker's MCP client:
/// the longest `wait` plus a margin, so the client never abandons a call
/// caucus is still holding. Claude Code reads it as the server's `timeout`
/// (milliseconds), codex as `tool_timeout_sec`.
pub const TOOL_TIMEOUT_SECS: u64 = MAX_WAIT_SECS + 60;

/// How often to probe the caucus control socket, and how many consecutive
/// failed probes mark caucus as gone. Two failures (~10s) tolerates a momentary
/// unbind/restart without leaving the leak alive for long.
const LIVENESS_PROBE_INTERVAL: Duration = Duration::from_secs(5);
const LIVENESS_FAILURES_TO_EXIT: u32 = 2;

/// Run `caucus mcp-serve`: serve the caucus tools over stdio, forwarding
/// each call to the control socket at `control_sock`.
///
/// Builds its own multi-thread tokio runtime, so concurrent tool calls
/// ([`serve_stdio`]) spread across threads.
///
/// Exits when *either* stdin reaches EOF (the parent agent closed the pipe) or
/// the caucus control socket becomes unreachable (`await_caucus_gone`). The
/// second path matters because the parent agent can be a Claude Code
/// daemon-held *spare* that outlives the caucus session that spawned it: its
/// stdin never closes, so without the liveness probe this server would leak
/// indefinitely after caucus exits.
pub fn run(control_sock: &Path, caller: Option<PanelId>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start tokio runtime for mcp-serve")?;

    let client = ControlClient::new(control_sock, caller);
    let dispatch = McpDispatch::new(tool_catalogue(), client);
    let control_sock = control_sock.to_path_buf();

    runtime.block_on(async move {
        tokio::select! {
            r = serve_stdio(dispatch) => r,
            () = await_caucus_gone(control_sock.clone()) => {
                tracing::info!(
                    sock = %control_sock.display(),
                    "caucus control socket unreachable; mcp-serve exiting"
                );
                Ok(())
            }
        }
    })
}

/// Whether the caucus control socket currently has a listener — a single
/// connect attempt. `false` for a missing path (caucus removed it on exit) or
/// a stale socket file with no listener (`ECONNREFUSED`).
async fn caucus_reachable(control_sock: &Path) -> bool {
    tokio::net::UnixStream::connect(control_sock).await.is_ok()
}

/// Resolve once caucus is gone: probe the control socket every
/// [`LIVENESS_PROBE_INTERVAL`] and return after [`LIVENESS_FAILURES_TO_EXIT`]
/// consecutive failures. A single success resets the counter, so a transient
/// blip never trips it.
async fn await_caucus_gone(control_sock: PathBuf) {
    let mut consecutive_failures = 0u32;
    loop {
        tokio::time::sleep(LIVENESS_PROBE_INTERVAL).await;
        if caucus_reachable(&control_sock).await {
            consecutive_failures = 0;
        } else {
            consecutive_failures += 1;
            if consecutive_failures >= LIVENESS_FAILURES_TO_EXIT {
                return;
            }
        }
    }
}

/// The MCP-config JSON registering the caucus MCP server for the main
/// worker panel `caller`'s Claude Code, passed inline to `--mcp-config`
/// (`docs/design.md` §0 #4, #5): an MCP server `caucus` whose command is
/// `caucus mcp-serve --control-sock <path> --caller <panel>`.
///
/// `caucus_bin` is the absolute path to the running `caucus` executable so the
/// spawned server is the exact same build.
pub fn mcp_config_json(caucus_bin: &Path, control_sock: &Path, caller: PanelId) -> Value {
    json!({
        "mcpServers": {
            "caucus": {
                "command": caucus_bin.display().to_string(),
                "args": [
                    "mcp-serve",
                    "--control-sock",
                    control_sock.display().to_string(),
                    "--caller",
                    caller.to_string(),
                ],
                "timeout": TOOL_TIMEOUT_SECS * 1000,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn caucus_reachable_tracks_the_listener() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("ctl.sock");
        // No socket file → unreachable (caucus never bound / removed it).
        assert!(!caucus_reachable(&sock).await);
        // A bound listener → reachable.
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        assert!(caucus_reachable(&sock).await);
        // Listener gone but the file lingers (stale) → unreachable
        // (ECONNREFUSED). This is the leak case: caucus exited.
        drop(listener);
        assert!(!caucus_reachable(&sock).await);
    }

    #[test]
    fn mcp_config_registers_caucus_server() {
        let caller = PanelId::new();
        let cfg = mcp_config_json(
            Path::new("/usr/local/bin/caucus"),
            Path::new("/tmp/caucus-ctl.sock"),
            caller,
        );
        let server = &cfg["mcpServers"]["caucus"];
        assert_eq!(server["command"], "/usr/local/bin/caucus");
        let args: Vec<&str> = server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert_eq!(
            args,
            vec![
                "mcp-serve",
                "--control-sock",
                "/tmp/caucus-ctl.sock",
                "--caller",
                &caller.to_string(),
            ]
        );
        assert_eq!(server["timeout"], TOOL_TIMEOUT_SECS * 1000);
    }
}
