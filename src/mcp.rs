//! MCP client connections and tool discovery for workers.

use crate::config::{McpServerConfig, McpTransport};

use anyhow::{Context as _, Result, anyhow};
use axum::http::{HeaderName, HeaderValue};
use rmcp::ClientHandler;
use rmcp::service::{NotificationContext, RoleClient, RunningService, ServiceError};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};

type McpClientSession = RunningService<RoleClient, McpClientHandler>;

/// Backoff ladder for eager restarts after an observed child exit.
///
/// Proportional growth (x4) starting small: 2s, 8s, 32s. Once the ladder is
/// exhausted the server is marked down — but `call_tool` still respawns on
/// demand, so a later tool call always gets a fresh attempt.
const EAGER_RESTART_BACKOFF_SECS: [u64; 3] = [2, 8, 32];

/// Liveness poll cadence while a session is running.
const LIVENESS_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Poll cadence while a server is down — the monitor is waiting for either a
/// successful on-demand respawn or the startup retry task.
const DOWN_POLL_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionState {
    Connecting,
    Connected,
    Failed(String),
    Disconnected,
}

impl McpConnectionState {
    /// Status-block annotation for this state, or `None` when healthy.
    ///
    /// Makes a crashed server visible in the status line instead of being
    /// listed as if it were connected.
    pub fn health_suffix(&self) -> Option<&'static str> {
        match self {
            McpConnectionState::Connected => None,
            McpConnectionState::Connecting => Some("reconnecting"),
            McpConnectionState::Disconnected | McpConnectionState::Failed(_) => Some("down"),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct McpServerStatus {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub state: McpConnectionState,
}

#[derive(Clone)]
struct McpClientHandler {
    tool_list_changed: Arc<AtomicBool>,
    client_info: rmcp::model::ClientInfo,
}

impl McpClientHandler {
    fn new(tool_list_changed: Arc<AtomicBool>) -> Self {
        let implementation =
            rmcp::model::Implementation::new("spacebot", env!("CARGO_PKG_VERSION"))
                .with_description("Spacebot MCP client");

        let client_info = rmcp::model::ClientInfo::new(
            rmcp::model::ClientCapabilities::default(),
            implementation,
        );

        Self {
            tool_list_changed,
            client_info,
        }
    }
}

impl ClientHandler for McpClientHandler {
    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        self.tool_list_changed.store(true, Ordering::SeqCst);
        std::future::ready(())
    }

    fn get_info(&self) -> rmcp::model::ClientInfo {
        self.client_info.clone()
    }
}

pub struct McpConnection {
    name: String,
    config: McpServerConfig,
    state: RwLock<McpConnectionState>,
    client: Mutex<Option<McpClientSession>>,
    tools: RwLock<Vec<rmcp::model::Tool>>,
    tool_list_changed: Arc<AtomicBool>,
    /// Serialises respawn attempts so the two heal paths (the liveness monitor
    /// and an on-demand tool call) cannot spawn two children for one server.
    reconnect_lock: Mutex<()>,
    /// Set once the liveness monitor for this connection has been spawned.
    monitor_started: AtomicBool,
}

#[cfg(feature = "metrics")]
fn set_mcp_connection_state(
    server_name: &str,
    connected: i64,
    connecting: i64,
    disconnected: i64,
    failed: i64,
    tools_registered: i64,
) {
    let metrics = crate::telemetry::Metrics::global();
    metrics
        .mcp_connections
        .with_label_values(&[server_name, "connected"])
        .set(connected);
    metrics
        .mcp_connections
        .with_label_values(&[server_name, "connecting"])
        .set(connecting);
    metrics
        .mcp_connections
        .with_label_values(&[server_name, "disconnected"])
        .set(disconnected);
    metrics
        .mcp_connections
        .with_label_values(&[server_name, "failed"])
        .set(failed);
    metrics
        .mcp_tools_registered
        .with_label_values(&[server_name])
        .set(tools_registered);
}

impl McpConnection {
    pub fn new(config: McpServerConfig) -> Self {
        Self {
            name: config.name.clone(),
            config,
            state: RwLock::new(McpConnectionState::Disconnected),
            client: Mutex::new(None),
            tools: RwLock::new(Vec::new()),
            tool_list_changed: Arc::new(AtomicBool::new(false)),
            reconnect_lock: Mutex::new(()),
            monitor_started: AtomicBool::new(false),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn state(&self) -> McpConnectionState {
        self.state.read().await.clone()
    }

    pub async fn is_connected(&self) -> bool {
        matches!(self.state().await, McpConnectionState::Connected)
    }

    /// True when no usable session is installed, or the installed session's
    /// service loop has stopped (child exit, transport close, cancellation).
    ///
    /// This is the physical liveness check. `state()` is only the *reported*
    /// health and can lag a child exit until something observes it.
    pub async fn session_closed(&self) -> bool {
        let guard = self.client.lock().await;
        match guard.as_ref() {
            // `is_closed()` only reports the service handle being cancelled or
            // dropped: when the child exits on its own the serve loop breaks
            // without cancelling its token, so that flag never flips. The
            // peer's sink closes as soon as the serve loop stops, which is the
            // actual physical-liveness signal for a dead child.
            Some(session) => session.is_closed() || session.peer().is_transport_closed(),
            None => true,
        }
    }

    /// Reported health: connected *and* backed by a live session.
    pub async fn is_alive(&self) -> bool {
        !self.session_closed().await && self.is_connected().await
    }

    /// Tear down any dead session and re-establish the connection.
    ///
    /// Shared by both heal paths — the liveness monitor's eager restart and
    /// `call_tool`'s on-demand respawn — and serialised by `reconnect_lock`.
    pub async fn respawn(&self) -> Result<()> {
        let _reconnect_guard = self.reconnect_lock.lock().await;

        // Drop the stale session first: `RunningService`'s drop cancels its
        // service loop, and leaving it in the slot would make a failed
        // handshake look like a live connection.
        let stale = self.client.lock().await.take();
        drop(stale);

        self.connect().await
    }

    /// Start this connection's liveness monitor (idempotent).
    ///
    /// The monitor watches for the MCP child exiting and eagerly restarts the
    /// server on the [`EAGER_RESTART_BACKOFF_SECS`] ladder. Once that ladder is
    /// exhausted the server is left marked down and the monitor goes back to
    /// waiting — the next tool call still respawns on demand.
    pub fn ensure_monitor(self: &Arc<Self>) {
        if self
            .monitor_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let connection = Arc::downgrade(self);
        tokio::spawn(async move {
            monitor_connection(connection).await;
        });
    }

    /// Up to [`EAGER_RESTART_BACKOFF_SECS`] restarts after an observed exit.
    ///
    /// Returns `true` as soon as a session is live again; `false` when the
    /// ladder is exhausted, in which case the connection is left marked down.
    async fn eager_restart(&self) -> bool {
        for (index, delay_secs) in EAGER_RESTART_BACKOFF_SECS.iter().enumerate() {
            if !self.session_closed().await {
                return true;
            }

            {
                let mut state = self.state.write().await;
                *state = McpConnectionState::Connecting;
            }

            tokio::time::sleep(Duration::from_secs(*delay_secs)).await;

            if !self.session_closed().await {
                return true;
            }

            match self.respawn().await {
                Ok(()) => return true,
                Err(error) => {
                    tracing::warn!(
                        server = %self.name,
                        attempt = index + 1,
                        max_attempts = EAGER_RESTART_BACKOFF_SECS.len(),
                        %error,
                        "mcp server restart attempt failed"
                    );
                }
            }
        }

        false
    }

    pub async fn connect(&self) -> Result<()> {
        #[cfg(feature = "metrics")]
        let connect_start = std::time::Instant::now();

        {
            let mut state = self.state.write().await;
            *state = McpConnectionState::Connecting;
        }

        #[cfg(feature = "metrics")]
        set_mcp_connection_state(&self.name, 0, 1, 0, 0, 0);

        let session_result = self.connect_session().await;
        let mut client_guard = self.client.lock().await;

        match session_result {
            Ok(session) => {
                let tools_result = session
                    .list_all_tools()
                    .await
                    .with_context(|| format!("failed to list tools for '{}'", self.name));

                let tools = match tools_result {
                    Ok(tools) => tools,
                    Err(error) => {
                        *client_guard = None;
                        drop(client_guard);

                        {
                            let mut cached_tools = self.tools.write().await;
                            cached_tools.clear();
                        }

                        let error_message = error.to_string();
                        let mut state = self.state.write().await;
                        *state = McpConnectionState::Failed(error_message.clone());

                        #[cfg(feature = "metrics")]
                        {
                            crate::telemetry::Metrics::global()
                                .mcp_connection_attempts_total
                                .with_label_values(&[&self.name, "failure"])
                                .inc();
                            set_mcp_connection_state(&self.name, 0, 0, 0, 1, 0);
                        }

                        return Err(anyhow!(error_message));
                    }
                };
                *client_guard = Some(session);
                drop(client_guard);

                #[cfg(feature = "metrics")]
                let tool_count = tools.len() as i64;

                {
                    let mut cached_tools = self.tools.write().await;
                    *cached_tools = tools;
                }
                self.tool_list_changed.store(false, Ordering::SeqCst);

                {
                    let mut state = self.state.write().await;
                    *state = McpConnectionState::Connected;
                }

                #[cfg(feature = "metrics")]
                {
                    let metrics = crate::telemetry::Metrics::global();
                    let elapsed = connect_start.elapsed().as_secs_f64();
                    metrics
                        .mcp_connection_attempts_total
                        .with_label_values(&[&self.name, "success"])
                        .inc();
                    metrics
                        .mcp_connection_duration_seconds
                        .with_label_values(&[&self.name])
                        .observe(elapsed);
                    set_mcp_connection_state(&self.name, 1, 0, 0, 0, tool_count);
                }

                Ok(())
            }
            Err(error) => {
                *client_guard = None;
                drop(client_guard);

                {
                    let mut cached_tools = self.tools.write().await;
                    cached_tools.clear();
                }

                let error_message = error.to_string();
                let mut state = self.state.write().await;
                *state = McpConnectionState::Failed(error_message.clone());

                #[cfg(feature = "metrics")]
                {
                    crate::telemetry::Metrics::global()
                        .mcp_connection_attempts_total
                        .with_label_values(&[&self.name, "failure"])
                        .inc();
                    set_mcp_connection_state(&self.name, 0, 0, 0, 1, 0);
                }

                Err(anyhow!(error_message))
            }
        }
    }

    /// Attempt connection with exponential backoff.
    ///
    /// 5s initial delay, doubling up to 60s cap, max 12 attempts. Follows the
    /// same retry pattern as `MessagingManager::spawn_retry_task`.
    pub async fn connect_with_retry(self: &Arc<Self>) -> bool {
        const MAX_ATTEMPTS: usize = 12;
        const INITIAL_DELAY_SECS: u64 = 5;
        const MAX_DELAY_SECS: u64 = 60;

        let mut delay_secs = INITIAL_DELAY_SECS;

        for attempt in 1..=MAX_ATTEMPTS {
            match self.connect().await {
                Ok(()) => {
                    #[cfg(feature = "metrics")]
                    if attempt > 1 {
                        let metrics = crate::telemetry::Metrics::global();
                        metrics
                            .mcp_reconnects_total
                            .with_label_values(&[&self.name])
                            .inc();
                    }
                    return true;
                }
                Err(error) => {
                    tracing::warn!(
                        server = %self.name,
                        attempt,
                        max_attempts = MAX_ATTEMPTS,
                        %error,
                        retry_in_secs = delay_secs,
                        "mcp connection failed, retrying"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                    delay_secs = (delay_secs * 2).min(MAX_DELAY_SECS);
                }
            }
        }

        tracing::error!(
            server = %self.name,
            "mcp connection failed after {MAX_ATTEMPTS} attempts, giving up"
        );
        false
    }

    pub async fn disconnect(&self) {
        let mut client_guard = self.client.lock().await;
        let mut session = client_guard.take();
        drop(client_guard);

        if let Some(client) = session.as_mut()
            && let Err(error) = client.close().await
        {
            tracing::warn!(
                server = %self.name,
                %error,
                "failed to close mcp session"
            );
        }

        {
            let mut cached_tools = self.tools.write().await;
            cached_tools.clear();
        }
        self.tool_list_changed.store(false, Ordering::SeqCst);

        let mut state = self.state.write().await;
        *state = McpConnectionState::Disconnected;

        #[cfg(feature = "metrics")]
        set_mcp_connection_state(&self.name, 0, 0, 1, 0, 0);
    }

    pub async fn list_tools(&self) -> Vec<rmcp::model::Tool> {
        if self.tool_list_changed.swap(false, Ordering::SeqCst)
            && let Err(error) = self.refresh_tools().await
        {
            tracing::warn!(server = %self.name, %error, "failed to refresh mcp tools");
        }

        self.tools.read().await.clone()
    }

    /// Call a tool, self-healing a dead connection.
    ///
    /// If the first attempt fails because the server's session is gone (child
    /// exit, transport close), the server is respawned and the call retried
    /// **once**. A failure on a *live* connection is returned unchanged — a
    /// tool that genuinely fails twice must not become a retry loop.
    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult> {
        match self.call_tool_once(tool_name, arguments.clone()).await {
            Ok(result) => Ok(result),
            Err(error) => {
                if !self.should_respawn_after_failure(&error).await {
                    return Err(error);
                }

                tracing::warn!(
                    server = %self.name,
                    tool = %tool_name,
                    %error,
                    "mcp tool call failed on a dead connection; respawning server and retrying once"
                );

                match self.respawn().await {
                    Ok(()) => self
                        .call_tool_once(tool_name, arguments)
                        .await
                        .context(format!(
                            "mcp server '{}' was restarted but '{}' still failed",
                            self.name, tool_name
                        )),
                    Err(restart_error) => Err(anyhow!(
                        "mcp server '{}' is down and could not be restarted: {restart_error}",
                        self.name
                    )),
                }
            }
        }
    }

    /// Whether a failed call is evidence of a dead connection rather than a
    /// server-side tool error.
    async fn should_respawn_after_failure(&self, error: &anyhow::Error) -> bool {
        if self.session_closed().await {
            return true;
        }

        // The service loop can lag a child exit by a tick, so also treat
        // transport-shaped errors as death evidence.
        looks_like_transport_failure(&error.to_string())
    }

    async fn call_tool_once(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult> {
        #[cfg(feature = "metrics")]
        let call_start = std::time::Instant::now();

        let arguments = match arguments {
            serde_json::Value::Object(map) => Some(map),
            serde_json::Value::Null => None,
            _ => {
                return Err(anyhow!("mcp tool arguments must be a JSON object or null"));
            }
        };

        let client_guard = self.client.lock().await;
        let Some(client) = client_guard.as_ref() else {
            return Err(anyhow!("mcp server '{}' is not connected", self.name));
        };

        let mut params = rmcp::model::CallToolRequestParams::new(Cow::Owned(tool_name.to_string()));
        if let Some(args) = arguments {
            params = params.with_arguments(args);
        }

        let result = client
            .call_tool(params)
            .await
            .map_err(service_error_to_anyhow);

        #[cfg(feature = "metrics")]
        {
            let metrics = crate::telemetry::Metrics::global();
            let elapsed = call_start.elapsed().as_secs_f64();
            metrics
                .mcp_tool_calls_total
                .with_label_values(&[&self.name, tool_name])
                .inc();
            metrics
                .mcp_tool_call_duration_seconds
                .with_label_values(&[&self.name, tool_name])
                .observe(elapsed);
        }

        result
    }

    async fn refresh_tools(&self) -> Result<()> {
        let client_guard = self.client.lock().await;
        let Some(client) = client_guard.as_ref() else {
            return Err(anyhow!("mcp server '{}' is not connected", self.name));
        };
        let tools = client
            .list_all_tools()
            .await
            .map_err(service_error_to_anyhow)?;
        drop(client_guard);

        let mut cached_tools = self.tools.write().await;
        *cached_tools = tools;
        Ok(())
    }

    async fn connect_session(&self) -> Result<McpClientSession> {
        let handler = McpClientHandler::new(self.tool_list_changed.clone());

        match &self.config.transport {
            McpTransport::Stdio { command, args, env } => {
                let resolved_command = interpolate_env_placeholders(command);
                let resolved_args = args
                    .iter()
                    .map(|arg| interpolate_env_placeholders(arg))
                    .collect::<Vec<_>>();
                let resolved_env = env
                    .iter()
                    .map(|(key, value)| (key.clone(), interpolate_env_placeholders(value)))
                    .collect::<HashMap<_, _>>();

                // NOTE (waiter-registry exclusion): rmcp's `TokioChildProcess`
                // spawns this stdio server child internally — spacebot never
                // holds the `tokio::process::Child`, so it cannot register the
                // PID with `crate::process_registry`. That is safe: rmcp's
                // `ChildWithCleanup::drop` kills *and* waits the child itself
                // (self-reaping), so it never leaves a zombie; and these
                // children are long-lived servers, not short-lived commands.
                // Every other spawn site in this crate routes through
                // `process_registry::spawn_managed` / `output_managed`.
                let mut child_command = tokio::process::Command::new(&resolved_command);
                child_command.env_clear();
                // Keep PATH so stdio servers launched via shims/shebangs
                // (for example `npx` -> `/usr/bin/env node`) can still
                // resolve their runtime without inheriting unrelated secrets,
                // and prepend the persistent tools bin dir so first-boot
                // provisioned binaries (nub's `nubx`) resolve as well.
                child_command.env("PATH", mcp_child_path(std::env::var_os("PATH").as_deref()));
                child_command.args(&resolved_args);
                child_command.envs(&resolved_env);

                let transport = rmcp::transport::TokioChildProcess::new(child_command)
                    .with_context(|| format!("failed to spawn stdio mcp server '{}'", self.name))?;

                rmcp::serve_client(handler, transport)
                    .await
                    .with_context(|| format!("failed to initialize mcp server '{}'", self.name))
            }
            McpTransport::Http { url, headers } => {
                let resolved_url = interpolate_env_placeholders(url);
                let resolved_headers = headers
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            interpolate_env_placeholders(value).trim().to_string(),
                        )
                    })
                    .collect::<HashMap<_, _>>();

                let mut custom_headers = HashMap::new();
                let mut auth_header_value = None;
                for (header_name, header_value) in resolved_headers {
                    if header_name.eq_ignore_ascii_case("authorization") {
                        HeaderValue::from_str(&header_value).with_context(|| {
                            format!(
                                "invalid mcp header value for '{}' on server '{}'",
                                header_name, self.name
                            )
                        })?;
                        auth_header_value = Some(header_value);
                        continue;
                    }
                    let parsed_name = HeaderName::from_str(&header_name).with_context(|| {
                        format!(
                            "invalid mcp header name '{}' for server '{}'",
                            header_name, self.name
                        )
                    })?;
                    let parsed_value = HeaderValue::from_str(&header_value).with_context(|| {
                        format!(
                            "invalid mcp header value for '{}' on server '{}'",
                            header_name, self.name
                        )
                    })?;
                    custom_headers.insert(parsed_name, parsed_value);
                }

                let mut transport_config =
                    rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                        resolved_url,
                    )
                    .custom_headers(custom_headers);

                if let Some(auth_value) = auth_header_value {
                    let token = parse_bearer_token(&auth_value, &self.name)?;
                    transport_config = transport_config.auth_header(&token);
                }

                let transport =
                    rmcp::transport::StreamableHttpClientTransport::from_config(transport_config);

                rmcp::serve_client(handler, transport)
                    .await
                    .with_context(|| format!("failed to initialize mcp server '{}'", self.name))
            }
        }
    }
}

pub struct McpManager {
    connections: RwLock<HashMap<String, Arc<McpConnection>>>,
    configs: RwLock<Vec<McpServerConfig>>,
}

impl McpManager {
    pub fn new(configs: Vec<McpServerConfig>) -> Self {
        Self {
            connections: RwLock::new(HashMap::new()),
            configs: RwLock::new(configs),
        }
    }

    pub async fn connect_all(&self) {
        let configs = self.configs.read().await.clone();
        for config in configs {
            if !config.enabled {
                continue;
            }

            let connection = self.upsert_connection(config).await;
            if let Err(error) = connection.connect().await {
                tracing::warn!(
                    server = %connection.name(),
                    %error,
                    "mcp server initial connection failed, starting background retry"
                );
                let conn = connection.clone();
                tokio::spawn(async move {
                    conn.connect_with_retry().await;
                });
            }
        }
    }

    pub async fn disconnect_all(&self) {
        let connections = self
            .connections
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for connection in connections {
            connection.disconnect().await;
        }
    }

    pub async fn get_tools(&self) -> Vec<crate::tools::mcp::McpToolAdapter> {
        let connections = self
            .connections
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();

        let mut adapters = Vec::new();
        for connection in connections {
            if !connection.is_connected().await {
                continue;
            }

            let server_name = connection.name().to_string();
            let tools = connection.list_tools().await;
            for tool in tools {
                adapters.push(crate::tools::mcp::McpToolAdapter::new(
                    server_name.clone(),
                    tool,
                    connection.clone(),
                ));
            }
        }

        adapters
    }

    /// Return namespaced tool names for all connected MCP servers.
    ///
    /// Used to inform the channel prompt about available MCP tools so the
    /// agent knows it can delegate work that uses them.
    pub async fn get_tool_names(&self) -> Vec<String> {
        let connections = self
            .connections
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();

        let mut names = Vec::new();
        for connection in connections {
            if !connection.is_connected().await {
                continue;
            }

            let server_name = connection.name().to_string();
            let tools = connection.list_tools().await;
            for tool in tools {
                let description = tool
                    .description
                    .as_ref()
                    .map(|d| d.as_ref().to_string())
                    .unwrap_or_default();
                names.push(format!(
                    "{} — {}",
                    tool.name,
                    if description.is_empty() {
                        format!("from {}", server_name)
                    } else {
                        description
                    }
                ));
            }
        }

        names
    }

    pub async fn reconnect(&self, name: &str) -> Result<()> {
        let config = self
            .configs
            .read()
            .await
            .iter()
            .find(|config| config.name == name)
            .cloned()
            .ok_or_else(|| anyhow!("mcp server '{}' is not configured", name))?;

        let (old_connection, connection) = {
            let mut connections = self.connections.write().await;
            let connection = Arc::new(McpConnection::new(config.clone()));
            let old_connection = connections.insert(name.to_string(), connection.clone());
            (old_connection, connection)
        };

        connection.ensure_monitor();

        if let Some(old_connection) = old_connection {
            old_connection.disconnect().await;
        }

        if !config.enabled {
            return Ok(());
        }

        let result = connection.connect().await;

        #[cfg(feature = "metrics")]
        if result.is_ok() {
            let metrics = crate::telemetry::Metrics::global();
            metrics
                .mcp_reconnects_total
                .with_label_values(&[name])
                .inc();
        }

        result
    }

    pub async fn reconcile(
        &self,
        old_configs: &[McpServerConfig],
        new_configs: &[McpServerConfig],
    ) {
        {
            let mut configs = self.configs.write().await;
            *configs = new_configs.to_vec();
        }

        let old_names = old_configs
            .iter()
            .map(|config| config.name.clone())
            .collect::<HashSet<_>>();
        let new_names = new_configs
            .iter()
            .map(|config| config.name.clone())
            .collect::<HashSet<_>>();

        for removed_name in old_names.difference(&new_names) {
            let removed_connection = self.connections.write().await.remove(removed_name);
            if let Some(connection) = removed_connection {
                connection.disconnect().await;
            }
        }

        let old_map = old_configs
            .iter()
            .map(|config| (config.name.clone(), config))
            .collect::<HashMap<_, _>>();

        for new_config in new_configs {
            if !new_config.enabled {
                let removed = self.connections.write().await.remove(&new_config.name);
                if let Some(connection) = removed {
                    connection.disconnect().await;
                }
                continue;
            }

            let should_reconnect = old_map
                .get(&new_config.name)
                .is_none_or(|old_config| *old_config != new_config);

            if should_reconnect {
                let removed = self.connections.write().await.remove(&new_config.name);
                if let Some(connection) = removed {
                    connection.disconnect().await;
                }

                let connection = self.upsert_connection(new_config.clone()).await;
                if let Err(error) = connection.connect().await {
                    tracing::warn!(
                        server = %new_config.name,
                        %error,
                        "failed to reconnect mcp server after config reload"
                    );
                    let conn = connection.clone();
                    tokio::spawn(async move {
                        conn.connect_with_retry().await;
                    });
                }
                continue;
            }

            let connection = self.connections.read().await.get(&new_config.name).cloned();
            if let Some(connection) = connection {
                if !connection.is_connected().await
                    && let Err(error) = connection.connect().await
                {
                    tracing::warn!(
                        server = %new_config.name,
                        %error,
                        "failed to connect unchanged mcp server"
                    );
                    let conn = connection.clone();
                    tokio::spawn(async move {
                        conn.connect_with_retry().await;
                    });
                }
            } else {
                let connection = self.upsert_connection(new_config.clone()).await;
                if let Err(error) = connection.connect().await {
                    tracing::warn!(
                        server = %new_config.name,
                        %error,
                        "failed to connect missing mcp server"
                    );
                    let conn = connection.clone();
                    tokio::spawn(async move {
                        conn.connect_with_retry().await;
                    });
                }
            }
        }
    }

    pub async fn statuses(&self) -> Vec<McpServerStatus> {
        let configs = self.configs.read().await.clone();
        let connections = self.connections.read().await.clone();

        let mut statuses = Vec::with_capacity(configs.len());
        for config in configs {
            let state = if let Some(connection) = connections.get(&config.name) {
                connection.state().await
            } else {
                McpConnectionState::Disconnected
            };

            statuses.push(McpServerStatus {
                name: config.name,
                enabled: config.enabled,
                transport: config.transport.kind().to_string(),
                state,
            });
        }

        statuses
    }

    async fn upsert_connection(&self, config: McpServerConfig) -> Arc<McpConnection> {
        let connection = {
            let mut connections = self.connections.write().await;
            connections
                .entry(config.name.clone())
                .or_insert_with(|| Arc::new(McpConnection::new(config)))
                .clone()
        };

        // Every connection gets one liveness monitor, started here so all
        // creation paths (startup, config reconcile, manual reconnect) are
        // covered.
        connection.ensure_monitor();
        connection
    }
}

/// Parse a Bearer token from an Authorization header value.
///
/// rmcp's `auth_header()` uses reqwest's `.bearer_auth()` which always
/// prepends `"Bearer "`. This function strips any `Bearer` prefix
/// (case-insensitive) and rejects non-Bearer schemes and empty tokens.
fn parse_bearer_token(auth_value: &str, server_name: &str) -> anyhow::Result<String> {
    let trimmed = auth_value.trim();
    if trimmed.is_empty() {
        anyhow::bail!("empty Authorization header value for mcp server '{server_name}'");
    }

    // Check if the value starts with a known scheme word (case-insensitive).
    // We split on the first space to detect "Bearer <token>" vs "Basic ..." etc.
    if let Some(space_pos) = trimmed.find(' ') {
        let scheme = &trimmed[..space_pos];
        if !scheme.eq_ignore_ascii_case("Bearer") {
            anyhow::bail!(
                "unsupported Authorization scheme '{scheme}' for mcp server \
                 '{server_name}': only Bearer tokens are supported (rmcp always \
                 sends Bearer auth). Remove the scheme prefix or use a Bearer token."
            );
        }
        let token = trimmed[space_pos + 1..].trim();
        if token.is_empty() {
            anyhow::bail!("empty Bearer token value for mcp server '{server_name}'");
        }
        Ok(token.to_string())
    } else if trimmed.eq_ignore_ascii_case("Bearer") {
        // Bare "Bearer" with no token value.
        anyhow::bail!("empty Bearer token value for mcp server '{server_name}'");
    } else {
        // Raw token with no scheme prefix — pass through as-is.
        Ok(trimmed.to_string())
    }
}

/// Watch a connection's session and restart the server when it stops.
///
/// Runs for the lifetime of the owning [`McpConnection`] — it holds only a
/// `Weak`, so it exits once the manager drops the connection.
///
/// Two phases: wait for a live session (a server that never came up is the
/// startup retry task's business), then watch that session until it stops.
/// Only an *observed* exit triggers the eager restart ladder.
async fn monitor_connection(connection: Weak<McpConnection>) {
    loop {
        // Phase 1 — wait for a live session.
        loop {
            let Some(connection) = connection.upgrade() else {
                return;
            };
            if !connection.session_closed().await {
                break;
            }
            drop(connection);
            tokio::time::sleep(DOWN_POLL_INTERVAL).await;
        }

        // Phase 2 — watch it until it stops.
        loop {
            let Some(connection) = connection.upgrade() else {
                return;
            };
            if connection.session_closed().await {
                break;
            }
            drop(connection);
            tokio::time::sleep(LIVENESS_POLL_INTERVAL).await;
        }

        let Some(connection) = connection.upgrade() else {
            return;
        };

        tracing::warn!(
            server = %connection.name,
            "mcp server child exited; attempting automatic restart"
        );

        if connection.eager_restart().await {
            tracing::info!(
                server = %connection.name,
                "mcp server restarted after child exit"
            );
        } else {
            tracing::error!(
                server = %connection.name,
                attempts = EAGER_RESTART_BACKOFF_SECS.len(),
                "mcp server is down after restart attempts; the next tool call will retry"
            );
        }
    }
}

/// True when an MCP client error describes a broken transport rather than a
/// server-side tool rejection.
///
/// Tool-level failures arrive as `Ok` results with `is_error`, so an `Err` here
/// is already transport-shaped; this only widens the case where the service
/// loop has not yet observed the child exit.
fn looks_like_transport_failure(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    const MARKERS: [&str; 6] = [
        "not connected",
        "closed",
        "transport",
        "broken pipe",
        "unexpected eof",
        "connection",
    ];

    MARKERS.iter().any(|marker| lowered.contains(marker))
}

fn service_error_to_anyhow(error: ServiceError) -> anyhow::Error {
    anyhow!(error.to_string())
}

/// PATH handed to stdio MCP server children: the instance's persistent tools
/// bin dir first (`{instance_root}/tools/bin` — `/data/tools/bin` on hosted
/// docker, `~/.spacebot/tools/bin` locally), then `existing` (the main
/// process PATH).
///
/// The entrypoint provisions durable binaries (nub's `nubx`, via mise) into
/// the tools bin at first boot. Sandboxed worker commands get that dir
/// prepended by the sandbox, but MCP children spawn outside the sandbox
/// (waiter-registry exclusion in `connect_session`), so their PATH must
/// include it here. Mirrors the sandbox's PATH construction.
fn mcp_child_path(existing: Option<&std::ffi::OsStr>) -> String {
    let tools_bin = crate::config::Config::default_instance_dir().join("tools/bin");
    match existing {
        Some(current) => {
            let mut paths = std::env::split_paths(current).collect::<Vec<_>>();
            paths.insert(0, tools_bin);
            std::env::join_paths(paths)
                .unwrap_or_else(|_| current.to_os_string())
                .to_string_lossy()
                .into_owned()
        }
        None => tools_bin.to_string_lossy().into_owned(),
    }
}

fn interpolate_env_placeholders(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;

    while let Some(start_offset) = value[cursor..].find("${") {
        let start = cursor + start_offset;
        output.push_str(&value[cursor..start]);

        let placeholder_start = start + 2;
        let Some(end_offset) = value[placeholder_start..].find('}') else {
            output.push_str(&value[start..]);
            return output;
        };

        let end = placeholder_start + end_offset;
        let var_name = &value[placeholder_start..end];
        if var_name.is_empty() {
            output.push_str("${}");
        } else {
            let resolved = std::env::var(var_name)
                .ok()
                .or_else(|| crate::config::resolve_env_value(&format!("secret:{var_name}")))
                .unwrap_or_default();
            output.push_str(&resolved);
        }

        cursor = end + 1;
    }

    output.push_str(&value[cursor..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bearer_token_strips_bearer_prefix() {
        let token = parse_bearer_token("Bearer abc123", "test").unwrap();
        assert_eq!(token, "abc123");
    }

    #[test]
    fn parse_bearer_token_case_insensitive() {
        assert_eq!(parse_bearer_token("bearer abc", "test").unwrap(), "abc");
        assert_eq!(parse_bearer_token("BEARER abc", "test").unwrap(), "abc");
        assert_eq!(parse_bearer_token("BeArEr abc", "test").unwrap(), "abc");
    }

    #[test]
    fn parse_bearer_token_raw_token_passthrough() {
        let token = parse_bearer_token("abc123", "test").unwrap();
        assert_eq!(token, "abc123");
    }

    #[test]
    fn parse_bearer_token_rejects_non_bearer_scheme() {
        let err = parse_bearer_token("Basic dXNlcjpwYXNz", "myserver").unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported Authorization scheme 'Basic'")
        );
        assert!(err.to_string().contains("myserver"));
    }

    #[test]
    fn parse_bearer_token_rejects_empty_value() {
        assert!(parse_bearer_token("", "test").is_err());
        assert!(parse_bearer_token("   ", "test").is_err());
    }

    #[test]
    fn parse_bearer_token_rejects_empty_bearer_value() {
        let err = parse_bearer_token("Bearer ", "test").unwrap_err();
        assert!(err.to_string().contains("empty Bearer token"));
    }

    #[test]
    fn parse_bearer_token_trims_whitespace() {
        assert_eq!(parse_bearer_token("  Bearer abc  ", "test").unwrap(), "abc");
        assert_eq!(
            parse_bearer_token("  raw_token  ", "test").unwrap(),
            "raw_token"
        );
    }

    #[test]
    fn interpolate_env_placeholders_no_placeholders() {
        assert_eq!(interpolate_env_placeholders("hello world"), "hello world");
    }

    #[test]
    fn interpolate_env_placeholders_literal_passthrough() {
        assert_eq!(interpolate_env_placeholders("no-vars-here"), "no-vars-here");
        assert_eq!(interpolate_env_placeholders("${"), "${");
        assert_eq!(interpolate_env_placeholders("${}"), "${}");
    }

    #[test]
    fn mcp_child_path_prepends_instance_tools_bin() {
        let existing = std::env::join_paths([
            std::path::PathBuf::from("/usr/bin"),
            std::path::PathBuf::from("/bin"),
        ])
        .unwrap();
        let joined = mcp_child_path(Some(existing.as_os_str()));
        let mut parts = std::env::split_paths(&joined);
        let first = parts.next().expect("tools bin entry");
        let parent = first.parent().expect("parent");
        assert_eq!(first.file_name().expect("file name"), "bin");
        assert_eq!(parent.file_name().expect("parent name"), "tools");
        assert!(
            parts.any(|part| part.as_path() == std::path::Path::new("/usr/bin")),
            "original PATH entries must be preserved after the prepend"
        );
    }

    #[test]
    fn mcp_child_path_without_main_path_is_tools_bin_only() {
        let joined = mcp_child_path(None);
        let parts: Vec<_> = std::env::split_paths(&joined).collect();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].file_name().expect("file name"), "bin");
    }

    #[test]
    fn eager_restart_ladder_is_proportional_and_bounded() {
        assert_eq!(EAGER_RESTART_BACKOFF_SECS, [2, 8, 32]);

        // Proportional growth (x4) from a small starting interval.
        let mut previous = EAGER_RESTART_BACKOFF_SECS[0];
        for delay in EAGER_RESTART_BACKOFF_SECS.iter().skip(1) {
            assert!(delay > &previous);
            assert_eq!(delay / previous, 4);
            previous = *delay;
        }
    }

    #[test]
    fn transport_failures_are_recognised() {
        assert!(looks_like_transport_failure(
            "MCP tool call failed: transport closed"
        ));
        assert!(looks_like_transport_failure(
            "mcp server 'browsee' is not connected"
        ));
        assert!(looks_like_transport_failure("unexpected EOF during read"));

        // A server-side tool rejection is not death evidence.
        assert!(!looks_like_transport_failure("tool reported an error"));
    }

    #[test]
    fn connection_states_map_to_status_suffixes() {
        assert_eq!(McpConnectionState::Connected.health_suffix(), None);
        assert_eq!(
            McpConnectionState::Connecting.health_suffix(),
            Some("reconnecting")
        );
        assert_eq!(
            McpConnectionState::Disconnected.health_suffix(),
            Some("down")
        );
        assert_eq!(
            McpConnectionState::Failed("handshake failed".into()).health_suffix(),
            Some("down")
        );
    }

    fn stdio_config(name: &str, command: &str, args: &[&str]) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            transport: McpTransport::Stdio {
                command: command.to_string(),
                args: args.iter().map(|arg| arg.to_string()).collect(),
                env: HashMap::new(),
            },
            enabled: true,
        }
    }

    #[tokio::test]
    async fn connection_without_a_session_reads_as_down() {
        let connection = McpConnection::new(stdio_config("mock", "python3", &[]));

        assert!(connection.session_closed().await);
        assert!(!connection.is_alive().await);
        assert_eq!(connection.state().await.health_suffix(), Some("down"));
    }

    #[tokio::test]
    async fn call_tool_respawns_a_dead_server_and_retries_once() {
        let connection = McpConnection::new(stdio_config(
            "mock",
            "python3",
            &["-u", "-c", MOCK_MCP_SERVER],
        ));

        connection.connect().await.expect("initial connect");
        assert!(connection.is_alive().await);

        // The mock exits as soon as this tool is called, killing the child.
        let killed = connection.call_tool("die", serde_json::json!({})).await;
        assert!(killed.is_err(), "a call into a dead child must fail");

        // Let the service loop observe the exit before the heal path runs.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(connection.session_closed().await);

        // Second call: the connection is dead, so it must be respawned and the
        // call retried transparently.
        let healed = connection
            .call_tool("echo", serde_json::json!({}))
            .await
            .expect("call must succeed after the server is respawned");

        assert!(!healed.content.is_empty());
        assert!(connection.is_alive().await);
    }

    /// Minimal MCP stdio server: newline-delimited JSON-RPC, replies to
    /// `initialize` / `tools/list` / `tools/call`, and exits when the `die`
    /// tool is called so the client has to heal.
    const MOCK_MCP_SERVER: &str = r#"
import json, os, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        params = msg.get("params") or {}
        send({"jsonrpc": "2.0", "id": msg_id, "result": {
            "protocolVersion": params.get("protocolVersion", "2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock-mcp", "version": "1.0.0"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"tools": [
            {"name": "echo", "description": "echo", "inputSchema": {"type": "object"}},
            {"name": "die", "description": "exit", "inputSchema": {"type": "object"}}]}})
    elif method == "tools/call":
        params = msg.get("params") or {}
        if params.get("name") == "die":
            os._exit(1)
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"content": [
            {"type": "text", "text": "ok"}]}})
    elif msg_id is not None:
        send({"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32601, "message": "no method"}})
"#;
}
