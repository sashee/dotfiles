//! The runner side of host-tools-mcp: the `mcp-register` CLI ([`cli`]), the
//! runner itself ([`register`]), and the runner protocol it speaks with the
//! broker. Everything here must stay free of the MCP stack (rmcp) and terminal
//! rendering (vt100): this crate is what gets built on remote boxes.

use std::env;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub mod cli;
pub mod register;

/// Longest tool name `tool_name` produces, and the registry's suffixed names keep to.
pub const MAX_TOOL_NAME_LEN: usize = 64;

pub fn log_root() -> PathBuf {
    env::var("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::temp_dir())
        .join("host-tools-mcp")
}

/// Filename of the broker's front socket — placed INSIDE [`log_root`] (alongside
/// the per-server registry dirs), not as a flat sibling: each consumer runs in a
/// bwrap sandbox whose `/tmp` is a private tmpfs with only the `host-tools-mcp/`
/// dir bind-mounted, so a flat sibling would be masked and unreachable. An
/// `ssh -R` forward maps this path; the remote must have the dir (one-time mkdir).
pub const BROKER_SOCKET_NAME: &str = "broker.sock";

/// Path the broker listens on. `mcp-register` connects here (the broker fans out
/// to the individual registries); an `ssh -R` forward maps this exact path.
pub fn broker_socket_path() -> PathBuf {
    log_root().join(BROKER_SOCKET_NAME)
}

pub fn debug_enabled() -> bool {
    matches!(
        env::var("MCP_REGISTER_DEBUG").as_deref(),
        Ok("1" | "true" | "yes" | "on")
    )
}

pub fn debug_log(message: impl std::fmt::Display) {
    if debug_enabled() {
        eprintln!("[mcp-register] {message}");
    }
}

#[derive(Debug, Clone)]
pub struct LiveServer {
    pub dir: PathBuf,
    pub socket_path: PathBuf,
}

/// Version of the runner protocol ([`RunnerToBroker`] / [`BrokerToRunner`]).
/// Bump it on any incompatible change: `mcp-register` and the broker must then
/// be updated together, and a mismatch is reported instead of misbehaving.
pub const RUNNER_PROTOCOL_VERSION: u32 = 1;

/// `mcp-register` (the runner) -> broker. The runner only executes its command
/// and reports raw facts; the broker, on the laptop side, builds the tool
/// definition, renders output and builds the result (see the parent crate's
/// `tool_call`). That keeps the binary copied to remote boxes small.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum RunnerToBroker {
    /// First message: the one command this runner executes.
    Register {
        version: u32,
        command: RegisteredCommand,
    },
    /// One line of a plain (non-VT) call's stdout or stderr.
    Output {
        call_id: String,
        stream: OutputStream,
        line: String,
    },
    /// Raw bytes read from a VT call's PTY, unrendered. Sent as bytes, not text:
    /// a read can end in the middle of a UTF-8 sequence.
    PtyOutput { call_id: String, bytes: Vec<u8> },
    /// The call's process ended, by itself or killed on timeout.
    Exited {
        call_id: String,
        code: Option<i32>,
        signal: Option<i32>,
        timed_out: bool,
    },
    /// The call could not run at all (e.g. the program does not exist).
    Failed { call_id: String, message: String },
}

/// Broker -> `mcp-register`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum BrokerToRunner {
    Registered,
    /// Registration refused (now, or later by a registry that joined): the
    /// runner exits with this message.
    Error { message: String },
    /// Run the registered command. `args` are the caller's trailing arguments
    /// (prefix mode only); the runner builds the argv itself, so the broker can
    /// never make it run anything but its own registered command.
    Run {
        call_id: String,
        args: Vec<String>,
        timeout_ms: Option<u64>,
        vt: bool,
    },
    Cancel { call_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// The one command a runner executes. Its MCP tool definition is built
/// broker-side (the parent crate's `tool_call::tool_definition`); only the
/// name lives here, since the runner logs it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RegisteredCommand {
    Shell { command: String },
    ArgvPrefix { argv: Vec<String> },
}

impl RegisteredCommand {
    pub fn shell(command: String) -> io::Result<Self> {
        if command.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing command",
            ));
        }
        Ok(Self::Shell { command })
    }

    pub fn argv_prefix(argv: Vec<String>) -> io::Result<Self> {
        if argv.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing command prefix",
            ));
        }
        Ok(Self::ArgvPrefix { argv })
    }

    /// Re-apply the constructors' checks to a command that arrived over the
    /// wire: deserialization bypasses them.
    pub fn validated(self) -> io::Result<Self> {
        match self {
            Self::Shell { command } => Self::shell(command),
            Self::ArgvPrefix { argv } => Self::argv_prefix(argv),
        }
    }

    pub fn tool_name(&self) -> String {
        match self {
            Self::Shell { command, .. } => {
                // One space-joined part (spaces sanitize to `_`): separate parts
                // would be concatenated by sanitize_tool_name without a separator.
                let mut words = command.split_whitespace();
                let name = words
                    .next()
                    .map(|first| {
                        std::iter::once(basename(first))
                            .chain(words)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                sanitize_tool_name(&[name])
            }
            Self::ArgvPrefix { argv, .. } => {
                let mut parts = Vec::new();
                if let Some((first, rest)) = argv.split_first() {
                    parts.push(basename(first).to_string());
                    parts.extend(rest.iter().cloned());
                }
                sanitize_tool_name(&parts)
            }
        }
    }
}

/// The broker at [`broker_socket_path`], if it is live. `mcp-register` connects
/// only here — the broker fans out to the individual registries. `None` when no
/// broker is listening (then `mcp-register` errors).
pub fn live_broker_server() -> Option<LiveServer> {
    broker_at(broker_socket_path())
}

/// `Some(server)` if `socket_path` is a connectable socket; `None` if it's
/// missing or not connectable (e.g. a stale regular file). Split out from
/// [`live_broker_server`] so it can be unit-tested with an arbitrary path.
fn broker_at(socket_path: PathBuf) -> Option<LiveServer> {
    if !socket_path.exists() {
        return None;
    }
    match UnixStream::connect(&socket_path) {
        Ok(stream) => {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            let dir = socket_path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| socket_path.clone());
            Some(LiveServer { dir, socket_path })
        }
        Err(error) => {
            debug_log(format!(
                "broker socket {} not connectable: {error}",
                socket_path.display()
            ));
            None
        }
    }
}

fn sanitize_tool_name(parts: &[String]) -> String {
    let mut name = parts
        .iter()
        .flat_map(|part| part.chars())
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    while name.contains("__") {
        name = name.replace("__", "_");
    }
    let trimmed = name.trim_matches('_');
    let capped = trimmed.chars().take(MAX_TOOL_NAME_LEN).collect::<String>();
    capped.trim_matches('_').to_string()
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::{broker_at, RegisteredCommand, MAX_TOOL_NAME_LEN};
    use std::os::unix::net::UnixListener;

    #[test]
    fn broker_at_requires_a_live_socket() {
        let base = std::env::temp_dir().join(format!("htm-broker-at-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // missing -> None
        assert!(broker_at(base.join("absent.sock")).is_none());

        // stale regular file -> None
        let stale = base.join("stale.sock");
        std::fs::write(&stale, b"not-a-socket").unwrap();
        assert!(broker_at(stale).is_none());

        // live listener -> Some
        let live = base.join("live.sock");
        let _listener = UnixListener::bind(&live).unwrap();
        let server = broker_at(live.clone()).expect("live socket should be Some");
        assert_eq!(server.socket_path, live);
        assert_eq!(server.dir, base);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tool_name_is_capped() {
        let command = RegisteredCommand::shell(
            "/tmp/this-is-a-very-long-command-name-that-keeps-going-and-going-and-going \
             with-even-more-arguments and-even-more-arguments"
                .into(),
        )
        .expect("command should parse");

        let tool_name = command.tool_name();
        assert!(tool_name.len() <= MAX_TOOL_NAME_LEN);
        assert_eq!(
            tool_name,
            "this_is_a_very_long_command_name_that_keeps_going_and_going_and"
        );
    }
}
