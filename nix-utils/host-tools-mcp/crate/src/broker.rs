//! Multiplexing broker for `host-tools-mcp`.
//!
//! The broker is a host-side process that bridges every `mcp-register` (local,
//! or remote over one ssh-forwarded socket) to the variable set of real
//! registry servers (Claude, OpenCode, ...) on the laptop:
//!
//!   `mcp-register` (runner)  --(runner protocol)-->  broker.sock (front)
//!   broker  --(registry protocol, one provider connection each)-->  /tmp/host-tools-mcp/<ts>/registry.sock (back)
//!
//! - Front: the broker serves a downstream runner ([`crate::RunnerToBroker`] /
//!   [`crate::BrokerToRunner`]). The runner only executes its one command and
//!   reports raw output; the broker does the rest on its behalf
//!   ([`crate::tool_call`]): the tool definition, argument validation, terminal
//!   rendering, progress and results. That keeps the runner — the binary copied
//!   to remote boxes — small.
//! - Back: the broker is a PROVIDER toward every live registry, registering the
//!   runner's tool and relaying calls. A reconciler keeps the upstream set in
//!   sync, so clients launched after the runner connects still get the tool.
//!   When a registry goes away, the calls it issued are cancelled on the runner.
//!
//! Each upstream registry has its own `call_id` space, so the broker rewrites
//! ids ([`CallRouter`]) to route a result back to the registry that issued the
//! call. All routing and call state for a downstream lives in its own task (no
//! shared mutable state); upstream relays are dumb pipes that tag messages with
//! an upstream id.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rmcp::model::{CallToolResult, Tool};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::tool_call::{failed_result, parse_arguments, tool_definition, CallOutput, Exit};
use crate::{
    debug_log, discover_live_servers, BrokerToRunner, LiveServer, ProgressUpdate,
    ProviderToServer, RegisteredCommand, RunnerToBroker, ServerToProvider,
    RUNNER_PROTOCOL_VERSION,
};
// `broker_socket_path` lives in the crate root (shared with mcp-register).
pub use crate::broker_socket_path;

/// How often the broker re-discovers live registries.
const DEFAULT_RECONCILE: Duration = Duration::from_secs(1);
/// Exit after this long with zero live registries (= no clients running).
const DEFAULT_IDLE_GRACE: Duration = Duration::from_secs(30);
/// Request id of the broker's registrations toward registries, so a registry's
/// rejection can be recognised as one.
const UPSTREAM_REGISTER_ID: u64 = 1;

/// Read a millisecond duration from `var`, falling back to `default`. Lets tests
/// shrink the reconcile/idle timings without waiting real seconds.
fn duration_from_env(var: &str, default: Duration) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(default)
}

fn reconcile_interval() -> Duration {
    duration_from_env("HOST_TOOLS_MCP_BROKER_RECONCILE_MS", DEFAULT_RECONCILE)
}

fn idle_grace() -> Duration {
    duration_from_env("HOST_TOOLS_MCP_BROKER_IDLE_MS", DEFAULT_IDLE_GRACE)
}

/// Bind the front socket, clearing a stale socket file if no live broker holds
/// it. Errors if another broker is already listening.
fn bind_listener(path: &Path) -> Result<UnixListener> {
    match UnixListener::bind(path) {
        Ok(listener) => Ok(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                anyhow::bail!("another broker is already listening at {}", path.display());
            }
            // stale socket from a crashed broker: remove and retry once.
            std::fs::remove_file(path)
                .with_context(|| format!("removing stale socket {}", path.display()))?;
            UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))
        }
        Err(error) => {
            Err(anyhow::Error::from(error)).with_context(|| format!("binding {}", path.display()))
        }
    }
}

/// Run the broker until it idle-exits (no live registries for [`IDLE_GRACE`]).
pub async fn run_broker(socket_path: PathBuf) -> Result<()> {
    if let Some(parent) = socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let listener = bind_listener(&socket_path)?;
    // Only the local user should reach the bridge.
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    debug_log(format!("broker listening at {}", socket_path.display()));

    let reconcile = reconcile_interval();
    let mut idle = IdleMonitor::new(idle_grace());
    let mut tick = tokio::time::interval(reconcile);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.context("accept on broker socket")?;
                debug_log("broker: downstream provider connected");
                tokio::spawn(handle_downstream(stream, reconcile));
            }
            _ = tick.tick() => {
                let empty = discover_live_servers().map(|s| s.is_empty()).unwrap_or(true);
                if idle.update(empty) {
                    debug_log("broker: no live registries; idle-exiting");
                    break;
                }
            }
        }
    }
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

/// Tracks how long the registry set has been empty, to drive idle-exit.
struct IdleMonitor {
    empty_since: Option<Instant>,
    grace: Duration,
}

impl IdleMonitor {
    fn new(grace: Duration) -> Self {
        Self { empty_since: None, grace }
    }

    /// Record the latest emptiness; returns `true` once empty for `grace`.
    fn update(&mut self, empty: bool) -> bool {
        if empty {
            let since = *self.empty_since.get_or_insert_with(Instant::now);
            since.elapsed() >= self.grace
        } else {
            self.empty_since = None;
            false
        }
    }
}

/// Translates between a downstream's single `call_id` space and the per-upstream
/// `call_id` spaces. `cid_f` = front (downstream-facing) id; `cid_u` = the
/// upstream's own id.
#[derive(Default)]
struct CallRouter {
    next: u64,
    fwd: HashMap<String, (u64, String)>,
    rev: HashMap<(u64, String), String>,
}

impl CallRouter {
    fn new() -> Self {
        Self::default()
    }

    /// Allocate (or reuse) a downstream-facing id for an upstream call.
    fn register_call(&mut self, upstream_id: u64, cid_u: String) -> String {
        let key = (upstream_id, cid_u);
        if let Some(existing) = self.rev.get(&key) {
            return existing.clone();
        }
        let cid_f = format!("b{}", self.next);
        self.next += 1;
        self.fwd.insert(cid_f.clone(), key.clone());
        self.rev.insert(key, cid_f.clone());
        cid_f
    }

    /// Resolve and CONSUME the mapping for a completed call (result path).
    fn resolve_result(&mut self, cid_f: &str) -> Option<(u64, String)> {
        let (upstream_id, cid_u) = self.fwd.remove(cid_f)?;
        self.rev.remove(&(upstream_id, cid_u.clone()));
        Some((upstream_id, cid_u))
    }

    /// Resolve without consuming (progress path — more updates may follow).
    fn resolve_keep(&self, cid_f: &str) -> Option<(u64, String)> {
        self.fwd.get(cid_f).cloned()
    }

    /// Reverse lookup for cancellation (upstream -> downstream-facing id).
    fn cid_f_for(&self, upstream_id: u64, cid_u: &str) -> Option<String> {
        self.rev.get(&(upstream_id, cid_u.to_string())).cloned()
    }

    /// Drop every mapping for an upstream that went away; returns the front ids
    /// of its calls, which nobody can receive a result for any more.
    fn drop_upstream(&mut self, upstream_id: u64) -> Vec<String> {
        let stale: Vec<String> = self
            .fwd
            .iter()
            .filter(|(_, (uid, _))| *uid == upstream_id)
            .map(|(cid_f, _)| cid_f.clone())
            .collect();
        for cid_f in &stale {
            if let Some((uid, cid_u)) = self.fwd.remove(cid_f) {
                self.rev.remove(&(uid, cid_u));
            }
        }
        stale
    }
}

/// A message that originated from a downstream runner connection.
enum DownstreamMsg {
    Msg(RunnerToBroker),
    /// A line that is not a runner message, e.g. from an `mcp-register` of a
    /// different version.
    Garbled(String),
    Closed,
}

/// An event from an upstream relay, tagged with which upstream it came from.
enum RelayEvent {
    FromUpstream { upstream_id: u64, msg: ServerToProvider },
    Closed { upstream_id: u64 },
}

/// Handle to a live upstream relay (one per registry, for this downstream).
struct RelayHandle {
    dir: PathBuf,
    to_upstream: mpsc::Sender<ProviderToServer>,
    join: tokio::task::JoinHandle<()>,
}

/// Serialize one protocol message as a newline-delimited JSON frame.
fn frame<T: serde::Serialize>(message: &T) -> std::io::Result<Vec<u8>> {
    let mut payload = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    payload.push(b'\n');
    Ok(payload)
}

async fn send_to_downstream(
    writer: &mut OwnedWriteHalf,
    message: &BrokerToRunner,
) -> std::io::Result<()> {
    writer.write_all(&frame(message)?).await
}

/// Read newline-delimited runner frames from a downstream and forward them to
/// the handler. Kept off the handler's `select!` because `read_line` is not
/// cancellation-safe.
async fn downstream_reader(reader: OwnedReadHalf, tx: mpsc::UnboundedSender<DownstreamMsg>) {
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => match serde_json::from_str::<RunnerToBroker>(line.trim_end()) {
                Ok(message) => {
                    if tx.send(DownstreamMsg::Msg(message)).is_err() {
                        return;
                    }
                }
                Err(_) => {
                    let _ = tx.send(DownstreamMsg::Garbled(line.trim_end().to_string()));
                    return;
                }
            },
            Err(_) => break,
        }
    }
    let _ = tx.send(DownstreamMsg::Closed);
}

/// One relay: connect to an upstream registry as a provider, pump messages we're
/// told to send, and forward everything the registry sends back to the handler.
async fn relay_task(
    upstream_id: u64,
    socket_path: PathBuf,
    mut to_upstream: mpsc::Receiver<ProviderToServer>,
    events: mpsc::UnboundedSender<RelayEvent>,
) {
    let stream = match UnixStream::connect(&socket_path).await {
        Ok(stream) => stream,
        Err(error) => {
            debug_log(format!(
                "broker: relay connect to {} failed: {error}",
                socket_path.display()
            ));
            let _ = events.send(RelayEvent::Closed { upstream_id });
            return;
        }
    };
    let (reader, mut writer) = stream.into_split();

    // Writer subtask: drains `to_upstream` until the handler drops the Sender
    // (which is how a removed relay is shut down -> the registry sees EOF and
    // deregisters our tools).
    let writer_task = tokio::spawn(async move {
        while let Some(message) = to_upstream.recv().await {
            let payload = match frame(&message) {
                Ok(payload) => payload,
                Err(_) => break,
            };
            if writer.write_all(&payload).await.is_err() {
                break;
            }
        }
    });

    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => match serde_json::from_str::<ServerToProvider>(line.trim_end()) {
                Ok(msg) => {
                    if events
                        .send(RelayEvent::FromUpstream { upstream_id, msg })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            },
            Err(_) => break,
        }
    }
    writer_task.abort();
    let _ = events.send(RelayEvent::Closed { upstream_id });
}

/// Check a runner's registration: same protocol version, and a well-formed
/// command (deserialization bypasses the constructors' checks).
fn accept_registration(version: u32, command: RegisteredCommand) -> Result<RegisteredCommand, String> {
    if version != RUNNER_PROTOCOL_VERSION {
        return Err(format!(
            "mcp-register speaks runner protocol v{version} but this broker speaks \
             v{RUNNER_PROTOCOL_VERSION}: update both to the same version"
        ));
    }
    command
        .validated()
        .map_err(|error| format!("invalid command: {error}"))
}

/// Send a progress update for a call to the registry that issued it.
async fn forward_progress(
    router: &CallRouter,
    relays: &HashMap<u64, RelayHandle>,
    cid_f: &str,
    update: ProgressUpdate,
) {
    if let Some((upstream_id, cid_u)) = router.resolve_keep(cid_f) {
        if let Some(relay) = relays.get(&upstream_id) {
            let _ = relay
                .to_upstream
                .send(ProviderToServer::ToolCallProgress {
                    call_id: cid_u,
                    progress: update.progress,
                    total: update.total,
                    message: update.message,
                })
                .await;
        }
    }
}

/// Send a call's result to the registry that issued it, ending the call.
async fn forward_result(
    router: &mut CallRouter,
    relays: &HashMap<u64, RelayHandle>,
    cid_f: &str,
    result: CallToolResult,
) {
    if let Some((upstream_id, cid_u)) = router.resolve_result(cid_f) {
        if let Some(relay) = relays.get(&upstream_id) {
            let _ = relay
                .to_upstream
                .send(ProviderToServer::ToolCallResult { call_id: cid_u, result })
                .await;
        }
    }
}

/// Cancel calls whose registry went away: nobody can receive their results.
async fn cancel_orphaned(
    writer: &mut OwnedWriteHalf,
    calls: &mut HashMap<String, CallOutput>,
    orphaned: Vec<String>,
) -> std::io::Result<()> {
    for cid_f in orphaned {
        if calls.remove(&cid_f).is_some() {
            send_to_downstream(writer, &BrokerToRunner::Cancel { call_id: cid_f }).await?;
        }
    }
    Ok(())
}

/// Drive one downstream runner: own its routing and call state, fan its tool
/// out to every live registry, run calls on it, and turn what it reports into
/// progress and results.
async fn handle_downstream(stream: UnixStream, reconcile_every: Duration) {
    let (reader, mut writer) = stream.into_split();
    let (down_tx, mut down_rx) = mpsc::unbounded_channel::<DownstreamMsg>();
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<RelayEvent>();
    tokio::spawn(downstream_reader(reader, down_tx));

    // The runner's command once registered; its tool definition derives from it.
    let mut command: Option<RegisteredCommand> = None;
    // Output of the calls in flight, by front id.
    let mut calls: HashMap<String, CallOutput> = HashMap::new();
    let mut relays: HashMap<u64, RelayHandle> = HashMap::new();
    let mut dirs: HashMap<PathBuf, u64> = HashMap::new();
    let mut router = CallRouter::new();
    let mut next_upstream_id: u64 = 0;
    let mut tick = tokio::time::interval(reconcile_every);

    loop {
        tokio::select! {
            down = down_rx.recv() => {
                let Some(down) = down else { break };
                match down {
                    DownstreamMsg::Closed => break,
                    DownstreamMsg::Garbled(line) => {
                        let start = line.chars().take(120).collect::<String>();
                        let message = format!(
                            "unrecognised message from mcp-register: {start}… \
                             (mcp-register and the broker must be the same version)"
                        );
                        let _ = send_to_downstream(&mut writer, &BrokerToRunner::Error { message }).await;
                        break;
                    }
                    DownstreamMsg::Msg(message) => match message {
                        RunnerToBroker::Register { version, command: registered } => {
                            match accept_registration(version, registered) {
                                Ok(registered) => {
                                    let tools = vec![tool_definition(&registered)];
                                    command = Some(registered);
                                    if send_to_downstream(&mut writer, &BrokerToRunner::Registered).await.is_err() {
                                        break;
                                    }
                                    for relay in relays.values() {
                                        let _ = relay.to_upstream.send(ProviderToServer::RegisterTools { id: UPSTREAM_REGISTER_ID, tools: tools.clone() }).await;
                                    }
                                }
                                Err(message) => {
                                    let _ = send_to_downstream(&mut writer, &BrokerToRunner::Error { message }).await;
                                    break;
                                }
                            }
                        }
                        RunnerToBroker::Output { call_id, stream, line } => {
                            if let Some(call) = calls.get_mut(&call_id) {
                                let update = call.line(stream, line);
                                forward_progress(&router, &relays, &call_id, update).await;
                            }
                        }
                        RunnerToBroker::PtyOutput { call_id, bytes } => {
                            if let Some(call) = calls.get_mut(&call_id) {
                                for update in call.pty_bytes(&bytes) {
                                    forward_progress(&router, &relays, &call_id, update).await;
                                }
                            }
                        }
                        RunnerToBroker::Exited { call_id, code, signal, timed_out } => {
                            if let Some(call) = calls.remove(&call_id) {
                                let (updates, result) = call.finish(Exit { code, signal, timed_out });
                                for update in updates {
                                    forward_progress(&router, &relays, &call_id, update).await;
                                }
                                forward_result(&mut router, &relays, &call_id, result).await;
                            }
                        }
                        RunnerToBroker::Failed { call_id, message } => {
                            if calls.remove(&call_id).is_some() {
                                forward_result(&mut router, &relays, &call_id, failed_result(message)).await;
                            }
                        }
                    },
                }
            }
            event = events_rx.recv() => {
                let Some(event) = event else { continue };
                match event {
                    RelayEvent::FromUpstream { upstream_id, msg } => match msg {
                        ServerToProvider::CallTool { call_id, arguments, .. } => {
                            let params = match command.as_ref() {
                                Some(registered) => parse_arguments(registered, &arguments),
                                None => Err(failed_result("no tool is registered".to_string())),
                            };
                            match params {
                                // Invalid arguments are answered here, without
                                // involving the runner.
                                Err(result) => {
                                    if let Some(relay) = relays.get(&upstream_id) {
                                        let _ = relay.to_upstream.send(ProviderToServer::ToolCallResult { call_id, result }).await;
                                    }
                                }
                                Ok(params) => {
                                    let cid_f = router.register_call(upstream_id, call_id);
                                    calls.insert(cid_f.clone(), CallOutput::new(&params));
                                    let run = BrokerToRunner::Run {
                                        call_id: cid_f,
                                        args: params.args,
                                        timeout_ms: params.timeout_ms,
                                        vt: params.vt,
                                    };
                                    if send_to_downstream(&mut writer, &run).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        ServerToProvider::CancelCall { call_id, .. } => {
                            if let Some(cid_f) = router.cid_f_for(upstream_id, &call_id) {
                                router.resolve_result(&cid_f);
                                calls.remove(&cid_f);
                                let _ = send_to_downstream(&mut writer, &BrokerToRunner::Cancel { call_id: cid_f }).await;
                            }
                        }
                        // A registry refused the tool (a name another provider
                        // holds just gets a suffix, but e.g. a provider
                        // registering its own name twice is refused), so it is
                        // not callable from that client:
                        // tell the runner rather than leave it believing the
                        // registration went through.
                        ServerToProvider::Error { in_reply_to: UPSTREAM_REGISTER_ID, message } => {
                            debug_log(format!(
                                "broker: registry {} rejected registration: {message}",
                                relays.get(&upstream_id).map(|relay| relay.dir.display().to_string()).unwrap_or_default()
                            ));
                            if send_to_downstream(&mut writer, &BrokerToRunner::Error { message }).await.is_err() {
                                break;
                            }
                        }
                        // Acks are not forwarded (the runner got the broker's own).
                        ServerToProvider::Success { .. } | ServerToProvider::Error { .. } => {}
                    },
                    RelayEvent::Closed { upstream_id } => {
                        if let Some(relay) = relays.remove(&upstream_id) {
                            relay.join.abort();
                            dirs.remove(&relay.dir);
                        }
                        let orphaned = router.drop_upstream(upstream_id);
                        if cancel_orphaned(&mut writer, &mut calls, orphaned).await.is_err() {
                            break;
                        }
                    }
                }
            }
            _ = tick.tick() => {
                let servers = discover_live_servers().unwrap_or_default();
                let tools = command.iter().map(tool_definition).collect::<Vec<_>>();
                let orphaned = reconcile(&servers, &mut dirs, &mut relays, &mut router, &mut next_upstream_id, &tools, &events_tx).await;
                if cancel_orphaned(&mut writer, &mut calls, orphaned).await.is_err() {
                    break;
                }
            }
        }
    }

    // Downstream gone: drop every relay so the registries see EOF and deregister.
    for (_, relay) in relays {
        relay.join.abort();
    }
}

/// Add relays for newly-seen registries and drop relays for ones that vanished.
/// Returns the front ids of the calls the vanished registries had in flight.
async fn reconcile(
    servers: &[LiveServer],
    dirs: &mut HashMap<PathBuf, u64>,
    relays: &mut HashMap<u64, RelayHandle>,
    router: &mut CallRouter,
    next_upstream_id: &mut u64,
    tools: &[Tool],
    events_tx: &mpsc::UnboundedSender<RelayEvent>,
) -> Vec<String> {
    let live: HashSet<&PathBuf> = servers.iter().map(|s| &s.dir).collect();

    for server in servers {
        if dirs.contains_key(&server.dir) {
            continue;
        }
        let upstream_id = *next_upstream_id;
        *next_upstream_id += 1;
        let (tx, rx) = mpsc::channel::<ProviderToServer>(64);
        let join = tokio::spawn(relay_task(
            upstream_id,
            server.socket_path.clone(),
            rx,
            events_tx.clone(),
        ));
        if !tools.is_empty() {
            let _ = tx
                .send(ProviderToServer::RegisterTools { id: UPSTREAM_REGISTER_ID, tools: tools.to_vec() })
                .await;
        }
        dirs.insert(server.dir.clone(), upstream_id);
        relays.insert(upstream_id, RelayHandle { dir: server.dir.clone(), to_upstream: tx, join });
        debug_log(format!("broker: relay opened for {}", server.dir.display()));
    }

    let gone: Vec<PathBuf> = dirs
        .keys()
        .filter(|dir| !live.contains(*dir))
        .cloned()
        .collect();
    let mut orphaned = Vec::new();
    for dir in gone {
        if let Some(upstream_id) = dirs.remove(&dir) {
            if let Some(relay) = relays.remove(&upstream_id) {
                relay.join.abort();
            }
            orphaned.extend(router.drop_upstream(upstream_id));
            debug_log(format!("broker: relay closed for {}", dir.display()));
        }
    }
    orphaned
}

#[cfg(test)]
mod tests {
    use super::{CallRouter, IdleMonitor, DEFAULT_IDLE_GRACE};
    use std::time::{Duration, Instant};

    #[test]
    fn router_translates_and_consumes_on_result() {
        let mut router = CallRouter::new();
        let a = router.register_call(7, "1".into());
        let b = router.register_call(9, "1".into()); // same cid_u, different upstream
        assert_ne!(a, b, "distinct upstreams must get distinct front ids");

        // progress keeps the mapping; result consumes it.
        assert_eq!(router.resolve_keep(&a), Some((7, "1".to_string())));
        assert_eq!(router.resolve_result(&a), Some((7, "1".to_string())));
        assert_eq!(router.resolve_result(&a), None, "result must consume mapping");
        assert_eq!(router.resolve_keep(&b), Some((9, "1".to_string())));
    }

    #[test]
    fn router_reuses_front_id_for_same_call() {
        let mut router = CallRouter::new();
        let first = router.register_call(1, "x".into());
        let again = router.register_call(1, "x".into());
        assert_eq!(first, again);
        assert_eq!(router.cid_f_for(1, "x"), Some(first));
    }

    #[test]
    fn router_drop_upstream_clears_its_calls() {
        let mut router = CallRouter::new();
        let a = router.register_call(1, "1".into());
        let _b = router.register_call(2, "1".into());
        assert_eq!(router.drop_upstream(1), vec![a.clone()], "returns the dropped calls");
        assert_eq!(router.resolve_keep(&a), None);
        assert!(router.cid_f_for(2, "1").is_some(), "other upstream untouched");
    }

    #[test]
    fn idle_monitor_fires_only_after_grace() {
        let mut idle = IdleMonitor::new(DEFAULT_IDLE_GRACE);
        assert!(!idle.update(false));
        // first empty observation starts the clock, does not fire yet.
        assert!(!idle.update(true));
        // a non-empty observation resets it.
        assert!(!idle.update(false));
        assert!(idle.empty_since.is_none());

        // simulate the grace having elapsed.
        idle.empty_since = Some(Instant::now() - DEFAULT_IDLE_GRACE - Duration::from_secs(1));
        assert!(idle.update(true), "should fire once empty for the grace period");
    }
}
