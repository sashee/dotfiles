use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::Result;
use chrono::Local;
use host_tools_mcp::{
    create_server_dir, free_tool_name, log_root, spill, ProviderToServer, ServerToProvider,
    SOCKET_NAME,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CancelledNotificationParam,
    InitializeRequestParams, InitializeResult, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, ProgressToken, RequestId, ServerCapabilities, ServerConfig,
    SubscriptionFilter, Tool,
};
use rmcp::service::{NotificationContext, RequestContext, SubscriptionContext, SubscriptionSink};
use rmcp::{ErrorData, Peer, RoleServer, ServerHandler, ServiceExt};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

fn open_log_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

#[derive(Clone)]
struct JsonLogger {
    path: Arc<Path>,
    /// `None` until the file is first opened; see [`JsonLogger::lazy`].
    file: Arc<Mutex<Option<File>>>,
}

impl JsonLogger {
    /// Creates the file now, so an unwritable path fails at startup.
    fn new(path: &Path) -> io::Result<Self> {
        let file = open_log_file(path)?;
        Ok(Self {
            path: Arc::from(path),
            file: Arc::new(Mutex::new(Some(file))),
        })
    }

    /// Defers creating the file until the first line is logged, so a
    /// connection that never speaks (the broker's once-a-second liveness probe)
    /// leaves no empty file behind.
    fn lazy(path: &Path) -> Self {
        Self {
            path: Arc::from(path),
            file: Arc::new(Mutex::new(None)),
        }
    }

    fn log_value<T: Serialize>(&self, direction: &str, message: &T) -> io::Result<()> {
        let message = serde_json::to_value(message).map_err(io::Error::other)?;
        let line = serde_json::json!({
            "timestamp": Local::now().format("%Y-%m-%d %H:%M:%S%.3f %z").to_string(),
            "direction": direction,
            "message": message,
        });
        let mut slot = self
            .file
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "failed to lock log file"))?;
        let file = match slot.take() {
            Some(file) => slot.insert(file),
            None => slot.insert(open_log_file(&self.path)?),
        };
        serde_json::to_writer(&mut *file, &line).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.flush()
    }

    fn log_frame(&self, direction: &str, frame: &[u8]) -> io::Result<()> {
        let message = serde_json::from_slice::<Value>(frame).map_err(io::Error::other)?;
        self.log_value(direction, &message)
    }
}

struct LoggingReader<R> {
    inner: R,
    logger: JsonLogger,
    buffer: Vec<u8>,
}

impl<R> LoggingReader<R> {
    fn new(inner: R, logger: JsonLogger) -> Self {
        Self {
            inner,
            logger,
            buffer: Vec::new(),
        }
    }

    fn log_available_lines(&mut self) -> io::Result<()> {
        while let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=index).collect::<Vec<_>>();
            let frame = trim_line_end(&line);
            if !frame.is_empty() {
                self.logger.log_frame("in", frame)?;
            }
        }
        Ok(())
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for LoggingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let filled_before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let newly_read = &buf.filled()[filled_before..];
                if !newly_read.is_empty() {
                    self.buffer.extend_from_slice(newly_read);
                    self.log_available_lines()?;
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

struct LoggingWriter<W> {
    inner: W,
    logger: JsonLogger,
    buffer: Vec<u8>,
}

impl<W> LoggingWriter<W> {
    fn new(inner: W, logger: JsonLogger) -> Self {
        Self {
            inner,
            logger,
            buffer: Vec::new(),
        }
    }

    fn log_written_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.buffer.extend_from_slice(bytes);
        while let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=index).collect::<Vec<_>>();
            let frame = trim_line_end(&line);
            if !frame.is_empty() {
                self.logger.log_frame("out", frame)?;
            }
        }
        Ok(())
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for LoggingWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(count)) => {
                if count > 0 {
                    self.log_written_bytes(&buf[..count])?;
                }
                Poll::Ready(Ok(count))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn trim_line_end(line: &[u8]) -> &[u8] {
    if let Some(trimmed) = line.strip_suffix(b"\n") {
        if let Some(trimmed) = trimmed.strip_suffix(b"\r") {
            trimmed
        } else {
            trimmed
        }
    } else {
        line
    }
}

#[derive(Clone)]
struct HostToolsMcp {
    state: Arc<SharedState>,
    /// Where `file: true` calls spill their results. Read-only config, not
    /// state: it lives beside the server's logs, inside the same per-process
    /// dir, so spilled results share their lifetime.
    results_dir: PathBuf,
}

struct SharedState {
    inner: Mutex<RegistryState>,
}

struct RegistryState {
    next_provider_id: u64,
    next_call_id: u64,
    peer: Option<Peer<RoleServer>>,
    /// Open `subscriptions/listen` streams, keyed by their request id.
    subscriptions: HashMap<RequestId, SubscriptionSink>,
    providers: HashMap<u64, ProviderConnection>,
    tools: BTreeMap<String, RegisteredTool>,
    active_calls: HashMap<String, ActiveCall>,
}

/// Who to tell when the tool list changes, cloned out of the lock so the sends
/// happen without holding it. A client before 2026-07-28 negotiates through
/// `initialize` and takes notifications on its session `peer`; from 2026-07-28
/// there is no `initialize`, and `tools/list_changed` is only delivered on a
/// `subscriptions/listen` stream.
struct ListChangedTargets {
    peer: Option<Peer<RoleServer>>,
    subscriptions: Vec<SubscriptionSink>,
}

impl RegistryState {
    fn list_changed_targets(&self) -> ListChangedTargets {
        ListChangedTargets {
            peer: self.peer.clone(),
            subscriptions: self.subscriptions.values().cloned().collect(),
        }
    }

    /// The listed name of the tool `provider_id` registered as `provider_name`.
    fn listed_name(&self, provider_id: u64, provider_name: &str) -> Option<String> {
        self.tools
            .iter()
            .find(|(_, registration)| {
                registration.provider_id == provider_id
                    && registration.provider_name == provider_name
            })
            .map(|(name, _)| name.clone())
    }
}

struct ProviderConnection {
    sender: mpsc::UnboundedSender<ServerToProvider>,
    /// Listed names (see [`RegisteredTool::provider_name`]).
    tools: BTreeSet<String>,
}

struct RegisteredTool {
    provider_id: u64,
    /// The name the provider registered, calls arrive under and it deregisters
    /// by. Differs from the listed name (`tool.name`) when another provider
    /// already held it and the registry picked a suffixed one.
    provider_name: String,
    tool: Tool,
}

struct ActiveCall {
    provider_id: u64,
    tool_name: String,
    mcp_request_id: RequestId,
    peer: Peer<RoleServer>,
    progress_token: Option<ProgressToken>,
    result_tx: oneshot::Sender<Result<CallToolResult, ErrorData>>,
}

struct StartedCall {
    call_id: String,
    provider_id: u64,
    /// The tool's name as the provider knows it; see [`RegisteredTool::provider_name`].
    provider_tool_name: String,
    sender: mpsc::UnboundedSender<ServerToProvider>,
    receiver: oneshot::Receiver<Result<CallToolResult, ErrorData>>,
    /// Whether `file` on this tool is the bridge's injected spill flag rather
    /// than a parameter the provider declared itself. Read from the same
    /// registration the call was routed by, so it cannot drift from the schema
    /// the client was shown.
    file_param_injected: bool,
}

impl SharedState {
    fn new() -> Self {
        Self {
            inner: Mutex::new(RegistryState {
                next_provider_id: 1,
                next_call_id: 1,
                peer: None,
                subscriptions: HashMap::new(),
                providers: HashMap::new(),
                tools: BTreeMap::new(),
                active_calls: HashMap::new(),
            }),
        }
    }

    fn set_peer(&self, peer: Peer<RoleServer>) {
        self.inner.lock().expect("registry lock poisoned").peer = Some(peer);
    }

    /// Whether any tools are registered, read under the same lock as the insert:
    /// a concurrent registration either sees this stream or is seen here.
    fn add_subscription(&self, sink: SubscriptionSink) -> bool {
        let mut inner = self.inner.lock().expect("registry lock poisoned");
        inner.subscriptions.insert(sink.id().clone(), sink);
        !inner.tools.is_empty()
    }

    fn remove_subscription(&self, id: &RequestId) {
        self.inner
            .lock()
            .expect("registry lock poisoned")
            .subscriptions
            .remove(id);
    }

    fn snapshot_tools(&self) -> Vec<Tool> {
        self.inner
            .lock()
            .expect("registry lock poisoned")
            .tools
            .values()
            .map(|registration| registration.tool.clone())
            .collect()
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.inner
            .lock()
            .expect("registry lock poisoned")
            .tools
            .get(name)
            .map(|registration| registration.tool.clone())
    }

    fn allocate_provider_id(&self) -> u64 {
        let mut inner = self.inner.lock().expect("registry lock poisoned");
        let provider_id = inner.next_provider_id;
        inner.next_provider_id += 1;
        provider_id
    }

    fn insert_provider(&self, provider_id: u64, sender: mpsc::UnboundedSender<ServerToProvider>) {
        self.inner
            .lock()
            .expect("registry lock poisoned")
            .providers
            .insert(
                provider_id,
                ProviderConnection {
                    sender,
                    tools: BTreeSet::new(),
                },
            );
    }

    fn register_tools(
        &self,
        provider_id: u64,
        tools: Vec<Tool>,
    ) -> Result<ListChangedTargets, String> {
        let mut inner = self.inner.lock().expect("registry lock poisoned");
        if !inner.providers.contains_key(&provider_id) {
            return Err(format!("unknown provider {provider_id}"));
        }

        let mut names = BTreeSet::new();
        for tool in &tools {
            let name = tool.name.to_string();
            if !names.insert(name.clone()) {
                return Err(format!(
                    "tool {name} appears multiple times in one registration"
                ));
            }
            if inner.listed_name(provider_id, &name).is_some() {
                return Err(format!("tool {name} is already registered by this provider"));
            }
        }

        // A name another provider holds is not an error: this one is listed
        // under a suffixed name, so both stay callable.
        let mut registrations = Vec::<RegisteredTool>::with_capacity(tools.len());
        for mut tool in tools {
            let provider_name = tool.name.to_string();
            let name = free_tool_name(&provider_name, |candidate| {
                inner.tools.contains_key(candidate)
                    || registrations
                        .iter()
                        .any(|registration| registration.tool.name == candidate)
            });
            tool.name = name.into();
            registrations.push(RegisteredTool {
                provider_id,
                provider_name,
                tool,
            });
        }

        for registration in registrations {
            let name = registration.tool.name.to_string();
            inner.tools.insert(name.clone(), registration);
            inner
                .providers
                .get_mut(&provider_id)
                .expect("provider must exist")
                .tools
                .insert(name);
        }

        Ok(inner.list_changed_targets())
    }

    fn deregister_tools(
        &self,
        provider_id: u64,
        names: &[String],
    ) -> Result<ListChangedTargets, String> {
        let mut inner = self.inner.lock().expect("registry lock poisoned");
        if !inner.providers.contains_key(&provider_id) {
            return Err(format!("unknown provider {provider_id}"));
        }

        // The provider deregisters by the names it registered, not the listed ones.
        let removed_names = names
            .iter()
            .map(|name| {
                inner.listed_name(provider_id, name).ok_or_else(|| {
                    format!("tool {name} is not registered by provider {provider_id}")
                })
            })
            .collect::<Result<BTreeSet<_>, _>>()?;

        let sender = inner
            .providers
            .get(&provider_id)
            .expect("provider must exist")
            .sender
            .clone();
        let call_ids = inner
            .active_calls
            .iter()
            .filter(|(_, call)| {
                call.provider_id == provider_id && removed_names.contains(&call.tool_name)
            })
            .map(|(call_id, _)| call_id.clone())
            .collect::<Vec<_>>();

        for name in &removed_names {
            inner.tools.remove(name);
        }
        if let Some(provider) = inner.providers.get_mut(&provider_id) {
            for name in &removed_names {
                provider.tools.remove(name);
            }
        }

        let targets = inner.list_changed_targets();
        let cancelled = call_ids
            .into_iter()
            .filter_map(|call_id| {
                inner.active_calls.remove(&call_id).map(|active_call| {
                    let _ = sender.send(ServerToProvider::CancelCall {
                        call_id: call_id.clone(),
                        reason: format!("tool {} was deregistered", active_call.tool_name),
                    });
                    let _ = active_call
                        .result_tx
                        .send(Err(cancellation_error("tool was deregistered")));
                })
            })
            .count();
        let _ = cancelled;
        Ok(targets)
    }

    /// Who to notify, if dropping the provider took tools off the list. Most
    /// connections never register anything (dozens per session), and telling
    /// the client about each one makes it re-fetch tools/list for nothing.
    fn disconnect_provider(&self, provider_id: u64) -> Option<ListChangedTargets> {
        let mut inner = self.inner.lock().expect("registry lock poisoned");
        let provider = inner.providers.remove(&provider_id)?;

        for name in &provider.tools {
            inner.tools.remove(name);
        }

        let call_ids = inner
            .active_calls
            .iter()
            .filter(|(_, call)| call.provider_id == provider_id)
            .map(|(call_id, _)| call_id.clone())
            .collect::<Vec<_>>();
        for call_id in call_ids {
            if let Some(active_call) = inner.active_calls.remove(&call_id) {
                let _ = active_call
                    .result_tx
                    .send(Err(cancellation_error("tool provider disconnected")));
            }
        }

        (!provider.tools.is_empty()).then(|| inner.list_changed_targets())
    }

    fn start_call(
        &self,
        request: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<StartedCall, ErrorData> {
        let mut inner = self.inner.lock().expect("registry lock poisoned");
        let registration = inner
            .tools
            .get(request.name.as_ref())
            .ok_or_else(|| ErrorData::method_not_found::<rmcp::model::CallToolRequestMethod>())?;
        let provider_id = registration.provider_id;
        let provider_tool_name = registration.provider_name.clone();
        let file_param_injected = spill::file_param_is_injected(&registration.tool);
        let sender = inner
            .providers
            .get(&provider_id)
            .ok_or_else(|| cancellation_error("tool provider disconnected"))?
            .sender
            .clone();
        let call_id = inner.next_call_id.to_string();
        inner.next_call_id += 1;
        let (result_tx, receiver) = oneshot::channel();
        inner.active_calls.insert(
            call_id.clone(),
            ActiveCall {
                provider_id,
                tool_name: request.name.to_string(),
                mcp_request_id: context.id.clone(),
                peer: context.peer.clone(),
                progress_token: context.meta.get_progress_token(),
                result_tx,
            },
        );

        Ok(StartedCall {
            call_id,
            provider_id,
            provider_tool_name,
            sender,
            receiver,
            file_param_injected,
        })
    }

    fn complete_call(&self, call_id: &str, result: CallToolResult) {
        if let Some(active_call) = self
            .inner
            .lock()
            .expect("registry lock poisoned")
            .active_calls
            .remove(call_id)
        {
            let _ = active_call.result_tx.send(Ok(result));
        }
    }

    fn cancel_call_from_client(&self, call_id: &str, reason: &str) {
        let maybe_sender = {
            let mut inner = self.inner.lock().expect("registry lock poisoned");
            let Some(active_call) = inner.active_calls.remove(call_id) else {
                return;
            };
            inner
                .providers
                .get(&active_call.provider_id)
                .map(|provider| provider.sender.clone())
        };
        if let Some(sender) = maybe_sender {
            let _ = sender.send(ServerToProvider::CancelCall {
                call_id: call_id.to_string(),
                reason: reason.to_string(),
            });
        }
    }

    fn cancel_call_by_request_id(&self, request_id: &RequestId, reason: &str) {
        let maybe_call_id = {
            let inner = self.inner.lock().expect("registry lock poisoned");
            inner
                .active_calls
                .iter()
                .find(|(_, active_call)| &active_call.mcp_request_id == request_id)
                .map(|(call_id, _)| call_id.clone())
        };

        if let Some(call_id) = maybe_call_id {
            self.cancel_call_from_client(&call_id, reason);
        }
    }

    fn progress_target(&self, call_id: &str) -> Option<(Peer<RoleServer>, ProgressToken)> {
        let inner = self.inner.lock().expect("registry lock poisoned");
        let active_call = inner.active_calls.get(call_id)?;
        let token = active_call.progress_token.clone()?;
        Some((active_call.peer.clone(), token))
    }
}

impl HostToolsMcp {
    /// Write a `file: true` result to `results_dir` and replace it with the
    /// path plus a preview. A write failure returns the result inline instead:
    /// a full tool result is worth more than the context the spill would save.
    fn spill_result(&self, call_id: &str, result: CallToolResult) -> CallToolResult {
        let files = spill::plan(&result, &self.results_dir, call_id);
        match spill::write_all(&files) {
            Ok(()) => spill::spilled_result(&files, result.is_error),
            Err(error) => spill::write_failed_result(result, &error),
        }
    }
}

impl ServerHandler for HostToolsMcp {
    fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<InitializeResult, ErrorData>> + Send + '_ {
        if context.peer.peer_info().is_none() {
            context.peer.set_peer_info(request);
        }
        self.state.set_peer(context.peer.clone());
        std::future::ready(Ok(self.get_info()))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        // The registry stores exactly what the provider registered; `file` is
        // added here, on the way out, so the client-facing schema is the only
        // place the injected parameter exists.
        let tools = self
            .state
            .snapshot_tools()
            .iter()
            .map(spill::with_file_param)
            .collect::<Vec<_>>();
        // No cache hints: for 2026-07-28 peers rmcp (>= 3.5.1) fills the required
        // `ttlMs: 0` / `cacheScope: "private"`, which suit a registry that changes
        // at runtime, and older peers get the legacy shape without them.
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.state
            .get_tool(name)
            .map(|tool| spill::with_file_param(&tool))
    }

    fn accepted_subscription_filter(
        &self,
        _requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        // rmcp's default (`None`) answers `subscriptions/listen` with -32601, which
        // leaves a 2026-07-28 client with no way to hear about tools registered after
        // its first `tools/list`. rmcp narrows this to what was requested.
        Some(SubscriptionFilter::builder().tools_list_changed().build())
    }

    fn listen(
        &self,
        context: SubscriptionContext,
    ) -> impl std::future::Future<Output = Result<(), ErrorData>> + Send + '_ {
        async move {
            let sink = context.sink().clone();
            let id = sink.id().clone();
            // rmcp sends the acknowledgment before calling listen(), so a provider can
            // register in between and notify a subscriber set without this stream: the
            // client would sit on a stale tools/list. Announce if anything is registered;
            // a registration racing this one notifies the stream itself or is seen here,
            // never both. Tools registered long before the listen cost one extra refetch.
            if self.state.add_subscription(sink.clone()) {
                let _ = sink.notify_tool_list_changed().await;
            }
            context.cancelled().await;
            self.state.remove_subscription(&id);
            Ok(())
        }
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        async move {
            let mut arguments = request.arguments.clone().unwrap_or_default();
            let started_call = self.state.start_call(&request, &context)?;
            // Strip the spill flag before forwarding: providers never declared
            // it, and most declare `additionalProperties: false`.
            let spill_to_file =
                started_call.file_param_injected && spill::take_file_flag(&mut arguments);
            let message = ServerToProvider::CallTool {
                call_id: started_call.call_id.clone(),
                tool: started_call.provider_tool_name.clone(),
                arguments,
            };

            if started_call.sender.send(message).is_err() {
                // The reader task's own disconnect will find the provider gone and
                // stay silent, so this is the one chance to report its tools removed.
                disconnect_and_notify(&self.state, started_call.provider_id).await;
                return Err(cancellation_error("tool provider disconnected"));
            }

            // rmcp 3 lets call_tool return a task handle instead of a result; this server
            // always runs the call to completion, so the plain CallToolResult converts in.
            tokio::select! {
                result = started_call.receiver => match result {
                    Ok(result) => result
                        .map(|result| if spill_to_file {
                            self.spill_result(&started_call.call_id, result)
                        } else {
                            result
                        })
                        .map(CallToolResponse::from),
                    Err(_) => Err(cancellation_error("tool provider disconnected")),
                },
                _ = context.ct.cancelled() => {
                    Err(cancellation_error("tool call cancelled"))
                }
            }
        }
    }

    fn on_cancelled(
        &self,
        notification: CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        // rmcp 3 made request_id optional (cancellation can now target a task instead).
        // This server only tracks calls by request id, so an id-less notification names
        // nothing we can cancel.
        if let Some(request_id) = &notification.request_id {
            self.state.cancel_call_by_request_id(
                request_id,
                notification
                    .reason
                    .as_deref()
                    .unwrap_or("tool call cancelled"),
            );
        }
        std::future::ready(())
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
        .build(),
        )
        .with_instructions(
            &format!(
                "Dynamic host tools are registered over the per-process UDS at {}/<datetime>/registry.sock",
                log_root().display()
            ),
        )
    }
}

async fn notify_tools_changed(targets: ListChangedTargets) {
    if let Some(peer) = targets.peer {
        let _ = peer.notify_tool_list_changed().await;
    }
    for sink in targets.subscriptions {
        let _ = sink.notify_tool_list_changed().await;
    }
}

async fn disconnect_and_notify(state: &SharedState, provider_id: u64) {
    if let Some(targets) = state.disconnect_provider(provider_id) {
        notify_tools_changed(targets).await;
    }
}

async fn handle_provider_message(
    state: Arc<SharedState>,
    provider_id: u64,
    message: ProviderToServer,
    sender: &mpsc::UnboundedSender<ServerToProvider>,
) {
    match message {
        ProviderToServer::RegisterTools { id, tools } => {
            match state.register_tools(provider_id, tools) {
                Ok(targets) => {
                    let _ = sender.send(ServerToProvider::Success { in_reply_to: id });
                    notify_tools_changed(targets).await;
                }
                Err(error) => {
                    let _ = sender.send(ServerToProvider::Error {
                        in_reply_to: id,
                        message: error,
                    });
                }
            }
        }
        ProviderToServer::DeregisterTools { id, tools } => {
            match state.deregister_tools(provider_id, &tools) {
                Ok(targets) => {
                    let _ = sender.send(ServerToProvider::Success { in_reply_to: id });
                    notify_tools_changed(targets).await;
                }
                Err(error) => {
                    let _ = sender.send(ServerToProvider::Error {
                        in_reply_to: id,
                        message: error,
                    });
                }
            }
        }
        ProviderToServer::ToolCallResult { call_id, result } => {
            state.complete_call(&call_id, result);
        }
        ProviderToServer::ToolCallProgress {
            call_id,
            progress,
            total,
            message,
        } => {
            if let Some((peer, token)) = state.progress_target(&call_id) {
                // #[non_exhaustive] in rmcp 3, so the struct literal is out; both optional
                // fields go through the consuming builder.
                let notification = ProgressNotificationParam::new(token, progress);
                let notification = match total {
                    Some(total) => notification.with_total(total),
                    None => notification,
                };
                let notification = match message {
                    Some(message) => notification.with_message(message),
                    None => notification,
                };
                let _ = peer.notify_progress(notification).await;
            }
        }
    }
}

async fn provider_writer_task(
    mut receiver: mpsc::UnboundedReceiver<ServerToProvider>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    logger: JsonLogger,
) {
    while let Some(message) = receiver.recv().await {
        if logger.log_value("out", &message).is_err() {
            break;
        }
        let payload = match serde_json::to_vec(&message) {
            Ok(payload) => payload,
            Err(_) => break,
        };
        if writer.write_all(&payload).await.is_err() || writer.write_all(b"\n").await.is_err() {
            break;
        }
    }
}

async fn provider_reader_task(
    state: Arc<SharedState>,
    provider_id: u64,
    reader: tokio::net::unix::OwnedReadHalf,
    logger: JsonLogger,
    sender: mpsc::UnboundedSender<ServerToProvider>,
) {
    let mut reader = BufReader::new(reader);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let raw = line.trim_end();
                let Ok(value) = serde_json::from_str::<Value>(raw) else {
                    disconnect_and_notify(&state, provider_id).await;
                    return;
                };
                if logger.log_value("in", &value).is_err() {
                    break;
                }
                let Ok(message) = serde_json::from_value::<ProviderToServer>(value) else {
                    disconnect_and_notify(&state, provider_id).await;
                    return;
                };
                handle_provider_message(state.clone(), provider_id, message, &sender).await;
            }
            Err(_) => break,
        }
    }

    disconnect_and_notify(&state, provider_id).await;
}

async fn provider_connection_task(
    state: Arc<SharedState>,
    provider_id: u64,
    stream: UnixStream,
    log_dir: PathBuf,
) {
    let logger = JsonLogger::lazy(&log_dir.join(format!("tool-provider-{provider_id}.log")));
    let (reader, writer) = stream.into_split();
    let (sender, receiver) = mpsc::unbounded_channel();
    state.insert_provider(provider_id, sender.clone());

    let writer_handle = tokio::spawn(provider_writer_task(receiver, writer, logger.clone()));
    provider_reader_task(state, provider_id, reader, logger, sender).await;
    writer_handle.abort();
}

async fn run_accept_loop(
    state: Arc<SharedState>,
    listener: UnixListener,
    log_dir: PathBuf,
) -> io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let provider_id = state.allocate_provider_id();
        tokio::spawn(provider_connection_task(
            state.clone(),
            provider_id,
            stream,
            log_dir.clone(),
        ));
    }
}

fn cancellation_error(reason: &str) -> ErrorData {
    ErrorData::internal_error(reason.to_string(), None)
}

#[tokio::main]
async fn main() -> Result<()> {
    let log_dir = create_server_dir()?;

    let stdio_logger = JsonLogger::new(&log_dir.join("server.log"))?;
    let stdin = LoggingReader::new(tokio::io::stdin(), stdio_logger.clone());
    let stdout = LoggingWriter::new(tokio::io::stdout(), stdio_logger);

    let state = Arc::new(SharedState::new());

    // Bind synchronously here (rather than inside the spawned task) so a failure
    // propagates to the process exit and is printed to stderr. A common, easily
    // missed failure: the socket path exceeds sun_path's 108-byte limit when
    // TMPDIR is deep (e.g. inside a Nix build sandbox), so include the length.
    let socket_path = log_dir.join(SOCKET_NAME);
    let _ = fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path).map_err(|error| {
        anyhow::anyhow!(
            "failed to bind registry socket {} ({} bytes; sun_path limit is 108): {error}",
            socket_path.display(),
            socket_path.as_os_str().len()
        )
    })?;
    let listener_handle = tokio::spawn(run_accept_loop(state.clone(), listener, log_dir.clone()));

    let results_dir = log_dir.join(spill::RESULTS_DIR);
    let server = HostToolsMcp { state, results_dir }
        .serve((stdin, stdout))
        .await?;
    let wait_result = server.waiting().await;
    listener_handle.abort();
    wait_result?;
    Ok(())
}
