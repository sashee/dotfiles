use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use chrono::Local;
use rmcp::model::{CallToolResult, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub mod broker;
pub mod spill;
pub mod tool_call;

// The runner protocol and socket paths live in the standalone `mcp-register`
// crate (so remote boxes can build the runner alone); re-exported so the broker,
// server and tests keep using them from here.
pub use mcp_register::{
    broker_socket_path, debug_enabled, debug_log, live_broker_server, log_root, BrokerToRunner,
    LiveServer, OutputStream, RegisteredCommand, RunnerToBroker, BROKER_SOCKET_NAME,
    MAX_TOOL_NAME_LEN, RUNNER_PROTOCOL_VERSION,
};

pub const SOCKET_NAME: &str = "registry.sock";

/// The name a registry lists a tool under: `requested` if it is free, else the
/// first free `<requested>_2`, `<requested>_3`, … cut to fit
/// [`MAX_TOOL_NAME_LEN`]. Two providers offering the same tool (e.g. `sh -c`
/// from two hosts) are then both callable; the first keeps the plain name.
pub fn free_tool_name(requested: &str, is_taken: impl Fn(&str) -> bool) -> String {
    std::iter::once(requested.to_string())
        .chain((2u64..).map(|n| suffixed_tool_name(requested, n)))
        .find(|candidate| !is_taken(candidate))
        .expect("an endless sequence of distinct names always has a free one")
}

fn suffixed_tool_name(requested: &str, n: u64) -> String {
    let suffix = format!("_{n}");
    let stem = requested
        .chars()
        .take(MAX_TOOL_NAME_LEN.saturating_sub(suffix.len()))
        .collect::<String>();
    format!("{}{suffix}", stem.trim_end_matches('_'))
}

pub fn create_server_dir() -> io::Result<PathBuf> {
    let root = log_root();
    fs::create_dir_all(&root)?;

    for attempt in 0..100u32 {
        let timestamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let dir = root.join(format!("{timestamp}{suffix}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique server directory",
    ))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderToServer {
    RegisterTools {
        id: u64,
        tools: Vec<Tool>,
    },
    DeregisterTools {
        id: u64,
        tools: Vec<String>,
    },
    ToolCallResult {
        #[serde(rename = "callId")]
        call_id: String,
        result: CallToolResult,
    },
    ToolCallProgress {
        #[serde(rename = "callId")]
        call_id: String,
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerToProvider {
    Success {
        #[serde(rename = "inReplyTo")]
        in_reply_to: u64,
    },
    Error {
        #[serde(rename = "inReplyTo")]
        in_reply_to: u64,
        message: String,
    },
    CallTool {
        #[serde(rename = "callId")]
        call_id: String,
        tool: String,
        arguments: Map<String, Value>,
    },
    CancelCall {
        #[serde(rename = "callId")]
        call_id: String,
        reason: String,
    },
}

/// Scan `log_root()` for live registry servers. Used by the **broker** to find
/// and fan out to the registries (`mcp-register` itself only talks to the broker).
pub fn discover_live_servers() -> io::Result<Vec<LiveServer>> {
    discover_in(&log_root())
}

fn discover_in(root: &Path) -> io::Result<Vec<LiveServer>> {
    if !root.exists() {
        debug_log(format!("discovery root {} does not exist", root.display()));
        return Ok(Vec::new());
    }

    debug_log(format!("scanning {} for live servers", root.display()));
    let mut servers = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let dir = entry.path();
        if !dir.is_dir() {
            debug_log(format!("skipping {}: not a directory", dir.display()));
            continue;
        }

        debug_log(format!("checking {}", dir.display()));

        let socket_path = dir.join(SOCKET_NAME);
        if !socket_path.exists() {
            debug_log(format!(
                "skipping {}: missing {}",
                dir.display(),
                socket_path.display()
            ));
            continue;
        }

        match UnixStream::connect(&socket_path) {
            Ok(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            Err(error) => {
                debug_log(format!(
                    "skipping {}: failed to connect to {}: {error}",
                    dir.display(),
                    socket_path.display()
                ));
                continue;
            }
        }

        debug_log(format!(
            "accepted {} with socket {}",
            dir.display(),
            socket_path.display()
        ));
        servers.push(LiveServer { dir, socket_path });
    }

    servers.sort_by(|left, right| left.dir.cmp(&right.dir));
    debug_log(format!("discovered {} live server(s)", servers.len()));
    Ok(servers)
}

#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}

pub fn progress_message(line_index: usize, stream: &str, line: &str) -> ProgressUpdate {
    ProgressUpdate {
        progress: line_index as f64,
        total: None,
        message: Some(format!("{stream}: {line}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{discover_in, free_tool_name, MAX_TOOL_NAME_LEN, SOCKET_NAME};
    use std::os::unix::net::UnixListener;

    #[test]
    fn free_tool_name_keeps_a_free_name_and_suffixes_a_taken_one() {
        assert_eq!(free_tool_name("sh_c", |_| false), "sh_c");
        assert_eq!(free_tool_name("sh_c", |name| name == "sh_c"), "sh_c_2");
        assert_eq!(
            free_tool_name("sh_c", |name| ["sh_c", "sh_c_2", "sh_c_3"].contains(&name)),
            "sh_c_4"
        );
    }

    #[test]
    fn free_tool_name_suffix_fits_the_length_cap() {
        let long = "a".repeat(MAX_TOOL_NAME_LEN);
        let name = free_tool_name(&long, |name| name == long);
        assert_eq!(name.len(), MAX_TOOL_NAME_LEN);
        assert!(name.ends_with("a_2"), "got {name:?}");
    }

    #[test]
    fn free_tool_name_does_not_double_the_separator_when_cutting() {
        // Cutting to make room for `_2` would leave the stem ending in `_`.
        let long = format!("{}_b", "a".repeat(MAX_TOOL_NAME_LEN - 3));
        let name = free_tool_name(&long, |name| name == long);
        assert!(!name.contains("__"), "got {name:?}");
        assert!(name.ends_with("a_2"), "got {name:?}");
    }

    #[test]
    fn discover_in_skips_non_sockets_and_returns_live_servers() {
        let base = std::env::temp_dir().join(format!("htm-discover-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // live: a real listening socket
        let live = base.join("live");
        std::fs::create_dir_all(&live).unwrap();
        let _listener = UnixListener::bind(live.join(SOCKET_NAME)).unwrap();

        // stale: a regular file where the socket should be (not connectable)
        let stale = base.join("stale");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join(SOCKET_NAME), b"not-a-socket").unwrap();

        // a top-level file (not a directory) must be ignored
        std::fs::write(base.join("loose.sock"), b"x").unwrap();

        let found = discover_in(&base).unwrap();
        assert_eq!(found.len(), 1, "only the live server is returned: {found:?}");
        assert_eq!(found[0].socket_path, live.join(SOCKET_NAME));

        let _ = std::fs::remove_dir_all(&base);
    }
}
