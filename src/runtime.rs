use crate::client::{ColabClient, HttpStatusError, COLAB_CLIENT_AGENT};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        http::{HeaderValue, Request},
        Error as WsError, Message,
    },
    MaybeTlsStream, WebSocketStream,
};
use url::Url;
use uuid::Uuid;

const MAX_RETAINED_STREAM_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const KITTY_CHUNK_SIZE: usize = 4096;
const WS_HANDSHAKE_ATTEMPT_TIMEOUTS: [Duration; 3] = [
    Duration::from_secs(6),
    Duration::from_secs(9),
    Duration::from_secs(10),
];
const WS_HANDSHAKE_RETRY_BACKOFF: Duration = Duration::from_millis(250);
const WS_KEEPALIVE_PING_INTERVAL: Duration = Duration::from_secs(15);

type KernelWsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

type StdinReadResult = io::Result<(usize, String)>;
type StdinJoinSlot = tokio::sync::Mutex<Option<tokio::task::JoinHandle<StdinReadResult>>>;

fn shared_stdin_slot() -> &'static StdinJoinSlot {
    static SLOT: OnceLock<StdinJoinSlot> = OnceLock::new();
    SLOT.get_or_init(|| tokio::sync::Mutex::new(None))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct RemoteKernelInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub execution_state: Option<String>,
    #[serde(default)]
    pub connections: Option<u64>,
    #[serde(default)]
    pub last_activity: Option<String>,
}

pub fn select_attachable_kernel(kernels: &[RemoteKernelInfo]) -> Option<&RemoteKernelInfo> {
    kernels.iter().max_by(|a, b| {
        let a_py = a.name.is_empty() || a.name.starts_with("python");
        let b_py = b.name.is_empty() || b.name.starts_with("python");
        a_py.cmp(&b_py)
            .then_with(|| a.connections.unwrap_or(0).cmp(&b.connections.unwrap_or(0)))
            .then_with(|| {
                a.last_activity
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.last_activity.as_deref().unwrap_or(""))
            })
    })
}

pub struct ColabRuntime {
    http: Client,
    base_url: String,
    token: String,
    pub kernel_id: Option<String>,
    pub session_id: String,
    ws_ping_interval: Duration,
}

impl ColabRuntime {
    pub fn new(
        http: Client,
        url: &str,
        token: &str,
        kernel_id: Option<String>,
        session_id: Option<String>,
    ) -> Self {
        Self {
            http,
            base_url: url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            kernel_id,
            session_id: session_id.unwrap_or_else(|| Uuid::new_v4().simple().to_string()),
            ws_ping_interval: WS_KEEPALIVE_PING_INTERVAL,
        }
    }

    fn kernel_api_url(&self, suffix: &str) -> Result<Url> {
        let mut url = Url::parse(&format!("{}/api/kernels{}", self.base_url, suffix))?;
        url.query_pairs_mut()
            .append_pair("authuser", "0")
            .append_pair("colab-runtime-proxy-token", &self.token);
        Ok(url)
    }

    /// Queries `GET /api/kernels/{kernel_id}` to authoritatively classify an existing kernel's
    /// HTTP status when a WebSocket upgrade handshake drops without an HTTP response code
    /// (for example, Google Front End closing TLS without `close_notify` on a 404 WS upgrade).
    /// Retries once after 400ms on transient network or timeout failures.
    async fn probe_existing_kernel_status(&self, kernel_id: &str) -> Result<StatusCode> {
        let check_url = self.kernel_api_url(&format!("/{kernel_id}"))?;
        let mut last_err = None;
        for attempt in 0..2 {
            let attempt_res = tokio::time::timeout(
                Duration::from_secs(10),
                self.http
                    .get(check_url.clone())
                    .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
                    .header("X-Colab-Runtime-Proxy-Token", &self.token)
                    .send(),
            )
            .await;

            match attempt_res {
                Ok(Ok(resp)) => return Ok(resp.status()),
                Ok(Err(e)) => {
                    last_err = Some(anyhow::Error::from(e.without_url()));
                }
                Err(_) => {
                    last_err = Some(anyhow::anyhow!("Timed out probing kernel status (10s)"));
                }
            }

            if attempt == 0 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Failed probing kernel status")))
    }

    /// Lists live Jupyter kernels on the remote runtime (`GET /api/kernels`).
    pub async fn list_kernels(&self) -> Result<Vec<RemoteKernelInfo>> {
        let list_url = self.kernel_api_url("")?;
        let resp = tokio::time::timeout(
            Duration::from_secs(10),
            self.http
                .get(list_url)
                .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
                .header("X-Colab-Runtime-Proxy-Token", &self.token)
                .send(),
        )
        .await
        .context("Timed out listing remote Jupyter kernels (10s)")?
        .map_err(|e| anyhow::Error::from(e.without_url()))?;

        if matches!(
            resp.status(),
            StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED
        ) {
            bail!("HTTP {}: Runtime session lost", resp.status().as_u16());
        }
        let kernels: Vec<RemoteKernelInfo> = resp
            .error_for_status()
            .map_err(|e| anyhow::anyhow!("GET /api/kernels failed: {}", e.without_url()))?
            .json()
            .await
            .context("Malformed JSON array from GET /api/kernels")?;
        Ok(kernels)
    }

    /// Allocates a fresh remote Jupyter kernel (`POST /api/kernels`).
    pub async fn create_kernel(&mut self) -> Result<String> {
        let start_url = self.kernel_api_url("")?;
        let mut last_err = None;
        for attempt in 0..3 {
            match self
                .http
                .post(start_url.clone())
                .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
                .header("X-Colab-Runtime-Proxy-Token", &self.token)
                .json(&json!({ "name": "python3" }))
                .send()
                .await
            {
                Ok(resp) => {
                    if matches!(
                        resp.status(),
                        StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED
                    ) {
                        bail!("HTTP {}: Runtime session lost", resp.status().as_u16());
                    }
                    let val: Value = resp
                        .error_for_status()
                        .map_err(|e| {
                            anyhow::anyhow!("POST /api/kernels failed: {}", e.without_url())
                        })?
                        .json()
                        .await?;
                    let id = val["id"]
                        .as_str()
                        .context("Missing kernel `id` in response")?
                        .to_string();
                    self.kernel_id = Some(id.clone());
                    return Ok(id);
                }
                Err(e) => {
                    last_err = Some(e.without_url());
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(2u64.pow(attempt + 1))).await;
                    }
                }
            }
        }
        Err(last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("Failed starting remote kernel")))
    }

    pub async fn restart_kernel(&mut self) -> Result<()> {
        let Some(existing) = self.kernel_id.clone() else {
            let _ = self.create_kernel().await?;
            return Ok(());
        };

        let url = self.kernel_api_url(&format!("/{existing}/restart"))?;
        let resp = self
            .http
            .post(url)
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
            .header("X-Colab-Runtime-Proxy-Token", &self.token)
            .body("{}")
            .send()
            .await
            .map_err(|e| anyhow::Error::from(e.without_url()))?;

        if resp.status().is_success() {
            return Ok(());
        }
        if resp.status() == StatusCode::UNAUTHORIZED {
            bail!("HTTP 401: Runtime proxy token expired or invalid");
        }
        if resp.status() == StatusCode::NOT_FOUND {
            self.kernel_id = None;
            let _ = self.create_kernel().await?;
            return Ok(());
        }
        let code = resp.status().as_u16();
        bail!("POST /api/kernels/{existing}/restart failed with HTTP {code}");
    }

    pub async fn shutdown_kernel(&self) -> Result<()> {
        let Some(kid) = &self.kernel_id else {
            return Ok(());
        };
        let url = self.kernel_api_url(&format!("/{kid}"))?;
        let _ = self
            .http
            .delete(url)
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
            .header("X-Colab-Runtime-Proxy-Token", &self.token)
            .send()
            .await;
        Ok(())
    }

    fn build_channels_ws_url(&self, kernel_id: &str) -> Result<String> {
        let parsed = Url::parse(&self.base_url)?;
        let scheme = if parsed.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        let host = parsed.host_str().context("Invalid runtime host")?;
        let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let path_prefix = parsed.path().trim_end_matches('/');

        let mut ws_url = Url::parse(&format!(
            "{scheme}://{host}{port_part}{path_prefix}/api/kernels/{kernel_id}/channels"
        ))?;
        ws_url
            .query_pairs_mut()
            .append_pair("session_id", &self.session_id)
            .append_pair("colab-runtime-proxy-token", &self.token);
        Ok(ws_url.to_string())
    }

    fn build_channels_ws_request(&self, target_kid: &str) -> Result<Request<()>> {
        let ws_url = self.build_channels_ws_url(target_kid)?;
        let mut req = ws_url.into_client_request()?;
        req.headers_mut().remove("Origin");
        req.headers_mut().insert(
            "X-Colab-Client-Agent",
            HeaderValue::from_static(COLAB_CLIENT_AGENT),
        );
        req.headers_mut().insert(
            "X-Colab-Runtime-Proxy-Token",
            HeaderValue::from_str(&self.token)?,
        );
        Ok(req)
    }

    async fn connect_channels_ws_with_timeouts(
        &mut self,
        target_kid: &str,
        attempt_timeouts: &[Duration],
        retry_on_transport_err: bool,
    ) -> Result<std::result::Result<KernelWsStream, Option<WsError>>> {
        let last_idx = attempt_timeouts.len().saturating_sub(1);
        for (attempt, &budget) in attempt_timeouts.iter().enumerate() {
            // Generate a fresh client `session_id` per WebSocket connection attempt so
            // Tornado's `ZMQChannelsHandler` does not hit `Replacing stale connection` or
            // replay buffered messages from prior CLI processes / stalled proxy sockets
            // (kernel execution state lives on `target_kid`, not `session_id`).
            self.session_id = Uuid::new_v4().simple().to_string();
            let req = self.build_channels_ws_request(target_kid)?;
            match tokio::time::timeout(budget, connect_async_with_config(req, None, true)).await {
                Ok(Ok((stream, _))) => return Ok(Ok(stream)),
                Ok(Err(WsError::Http(resp))) => return Ok(Err(Some(WsError::Http(resp)))),
                Ok(Err(ws_err)) => {
                    if retry_on_transport_err && attempt < last_idx {
                        tracing::debug!(
                            "Jupyter WS transport error on attempt {} ({ws_err}); retrying...",
                            attempt + 1
                        );
                        tokio::time::sleep(WS_HANDSHAKE_RETRY_BACKOFF).await;
                        continue;
                    }
                    return Ok(Err(Some(ws_err)));
                }
                Err(_) => {
                    if attempt < last_idx {
                        tracing::debug!(
                            "Jupyter WS handshake timed out after {:?}; retrying on fresh socket...",
                            budget
                        );
                        tokio::time::sleep(WS_HANDSHAKE_RETRY_BACKOFF).await;
                        continue;
                    }
                    return Ok(Err(None));
                }
            }
        }
        Ok(Err(None))
    }

    fn make_jupyter_msg(
        &self,
        channel: &str,
        msg_type: &str,
        content: Value,
        parent_header: Value,
    ) -> (String, Value) {
        let msg_id = Uuid::new_v4().simple().to_string();
        let msg = json!({
            "channel": channel,
            "header": {
                "msg_id": msg_id,
                "username": "colab-cli",
                "session": self.session_id,
                "date": Utc::now().to_rfc3339(),
                "msg_type": msg_type,
                "version": "5.3",
            },
            "parent_header": parent_header,
            "metadata": {},
            "content": content,
            "buffers": [],
        });
        (msg_id, msg)
    }

    /// Executes `code` over the Jupyter WebSocket channel, optionally streaming outputs,
    /// handling stdin `input_request` prompts, and intercepting `colab_request` for DriveFS.
    pub async fn execute_code(
        &mut self,
        code: &str,
        allow_stdin: bool,
        idle_timeout_secs: Option<f64>,
        on_output: Option<&mut (dyn FnMut(&Value) + Send)>,
        drive_hook_ctx: Option<(&ColabClient, &str)>,
    ) -> Result<Vec<Value>> {
        self.execute_code_with_cold_prelude(
            None,
            code,
            allow_stdin,
            idle_timeout_secs,
            on_output,
            drive_hook_ctx,
        )
        .await
    }

    /// Executes `code` over the Jupyter WebSocket channel. When `cold_prelude` is provided and
    /// this call allocates a brand-new remote kernel (either initially or via an explicit
    /// `HTTP 404` reaped-kernel lifecycle transition on the WebSocket handshake), `cold_prelude`
    /// is prepended to `code` inside the single `execute_request` frame.
    pub async fn execute_code_with_cold_prelude(
        &mut self,
        cold_prelude: Option<&str>,
        code: &str,
        allow_stdin: bool,
        idle_timeout_secs: Option<f64>,
        on_output: Option<&mut (dyn FnMut(&Value) + Send)>,
        drive_hook_ctx: Option<(&ColabClient, &str)>,
    ) -> Result<Vec<Value>> {
        self.execute_code_with_setup(
            None,
            cold_prelude,
            code,
            allow_stdin,
            idle_timeout_secs,
            on_output,
            drive_hook_ctx,
        )
        .await
    }

    /// Executes `code` over the Jupyter WebSocket channel, optionally running a silent,
    /// non-history `silent_setup` request first on the **same** upgraded WebSocket connection
    /// (avoiding back-to-back WebSocket handshakes and Tornado stale-session replacement races),
    /// and optionally prepending `cold_prelude` when this call allocates a brand-new kernel.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_code_with_setup(
        &mut self,
        silent_setup: Option<&str>,
        cold_prelude: Option<&str>,
        code: &str,
        allow_stdin: bool,
        idle_timeout_secs: Option<f64>,
        mut on_output: Option<&mut (dyn FnMut(&Value) + Send)>,
        drive_hook_ctx: Option<(&ColabClient, &str)>,
    ) -> Result<Vec<Value>> {
        let timeout_dur = idle_timeout_secs
            .filter(|&secs| secs != 0.0)
            .map(Duration::try_from_secs_f64)
            .transpose()
            .context("Invalid kernel idle timeout")?;

        let mut reused_candidate = self.kernel_id.clone();

        let (outputs, reply_content) = 'kernel_attempt: loop {
            let (mut ws, created_fresh_kernel) = match reused_candidate.clone() {
                Some(existing_kid) => {
                    match self
                        .connect_channels_ws_with_timeouts(
                            &existing_kid,
                            &WS_HANDSHAKE_ATTEMPT_TIMEOUTS,
                            false,
                        )
                        .await?
                    {
                        Ok(stream) => (stream, false),
                        Err(Some(WsError::Http(resp))) if resp.status().as_u16() == 401 => {
                            bail!("HTTP 401: Runtime proxy token expired or invalid");
                        }
                        Err(Some(WsError::Http(resp))) if resp.status().as_u16() == 404 => {
                            reused_candidate = None;
                            self.kernel_id = None;
                            continue 'kernel_attempt;
                        }
                        Err(Some(WsError::Http(resp))) => {
                            return Err(WsError::Http(resp))
                                .context("Failed connecting to Jupyter kernel WebSocket");
                        }
                        Err(Some(ws_err)) => {
                            match self.probe_existing_kernel_status(&existing_kid).await {
                                Ok(StatusCode::NOT_FOUND) => {
                                    reused_candidate = None;
                                    self.kernel_id = None;
                                    continue 'kernel_attempt;
                                }
                                Ok(StatusCode::UNAUTHORIZED) => {
                                    bail!("HTTP 401: Runtime proxy token expired or invalid");
                                }
                                Ok(_) | Err(_) => {
                                    return Err(ws_err)
                                        .context("Failed connecting to Jupyter kernel WebSocket");
                                }
                            }
                        }
                        Err(None) => {
                            bail!("Timed out connecting to Jupyter kernel WebSocket (25s)")
                        }
                    }
                }
                None => {
                    let fresh_kid = self.create_kernel().await?;
                    let stream = match self
                        .connect_channels_ws_with_timeouts(
                            &fresh_kid,
                            &WS_HANDSHAKE_ATTEMPT_TIMEOUTS,
                            true,
                        )
                        .await?
                    {
                        Ok(stream) => stream,
                        Err(Some(WsError::Http(r))) if r.status().as_u16() == 401 => {
                            bail!("HTTP 401: Runtime proxy token expired or invalid");
                        }
                        Err(Some(other)) => {
                            return Err(anyhow::Error::from(other)
                                .context("Failed connecting to Jupyter kernel WebSocket"));
                        }
                        Err(None) => {
                            bail!("Timed out connecting to Jupyter kernel WebSocket (25s)");
                        }
                    };
                    (stream, true)
                }
            };

            let mut received_any_jupyter_frame = false;

            if let Some(setup_py) = silent_setup.filter(|s| !s.trim().is_empty()) {
                let (setup_msg_id, setup_msg) = self.make_jupyter_msg(
                    "shell",
                    "execute_request",
                    json!({
                        "code": setup_py,
                        "silent": true,
                        "store_history": false,
                        "user_expressions": {},
                        "allow_stdin": false,
                        "stop_on_error": true,
                    }),
                    json!({}),
                );

                if let Err(send_err) = ws.send(Message::Text(setup_msg.to_string())).await {
                    if let Some(existing_kid) = reused_candidate.take() {
                        match self.probe_existing_kernel_status(&existing_kid).await {
                            Ok(StatusCode::NOT_FOUND) => {
                                self.kernel_id = None;
                                continue 'kernel_attempt;
                            }
                            Ok(StatusCode::UNAUTHORIZED) => {
                                bail!("HTTP 401: Runtime proxy token expired or invalid");
                            }
                            Ok(_) | Err(_) => {}
                        }
                    }
                    return Err(send_err)
                        .context("Failed sending preflight execute_request to Jupyter WebSocket");
                }

                let mut setup_saw_idle = false;
                let mut setup_replied = false;
                let setup_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                let mut setup_ping = tokio::time::interval(self.ws_ping_interval);
                setup_ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let _ = setup_ping.tick().await;
                while !(setup_saw_idle && setup_replied) {
                    let next_frame = tokio::select! {
                        frame = ws.next() => frame,
                        _ = tokio::time::sleep_until(setup_deadline) => {
                            let _ = ws.close(None).await;
                            bail!("Timeout waiting for kernel preflight setup (30s).");
                        }
                        _ = setup_ping.tick() => {
                            let _ = ws.send(Message::Ping(Vec::new())).await;
                            continue;
                        }
                    };

                    let Some(frame_res) = next_frame else {
                        if !received_any_jupyter_frame {
                            if let Some(existing_kid) = reused_candidate.take() {
                                match self.probe_existing_kernel_status(&existing_kid).await {
                                    Ok(StatusCode::NOT_FOUND) => {
                                        self.kernel_id = None;
                                        continue 'kernel_attempt;
                                    }
                                    Ok(StatusCode::UNAUTHORIZED) => {
                                        bail!("HTTP 401: Runtime proxy token expired or invalid");
                                    }
                                    Ok(_) | Err(_) => {}
                                }
                            }
                        }
                        bail!("Kernel WebSocket closed unexpectedly during preflight setup.");
                    };

                    let raw_frame = match frame_res {
                        Ok(f) => f,
                        Err(frame_err) => {
                            if !received_any_jupyter_frame {
                                if let Some(existing_kid) = reused_candidate.take() {
                                    match self.probe_existing_kernel_status(&existing_kid).await {
                                        Ok(StatusCode::NOT_FOUND) => {
                                            self.kernel_id = None;
                                            continue 'kernel_attempt;
                                        }
                                        Ok(StatusCode::UNAUTHORIZED) => {
                                            bail!(
                                                "HTTP 401: Runtime proxy token expired or invalid"
                                            );
                                        }
                                        Ok(_) | Err(_) => {}
                                    }
                                }
                            }
                            return Err(frame_err).context("Jupyter kernel WebSocket stream error");
                        }
                    };

                    let msg: Value = match raw_frame {
                        Message::Text(t) => match serde_json::from_str(&t) {
                            Ok(v) => v,
                            Err(_) => continue,
                        },
                        Message::Binary(b) => match decode_jupyter_ws_binary_frame(&b) {
                            Some(v) => v,
                            None => continue,
                        },
                        Message::Ping(p) => {
                            let _ = ws.send(Message::Pong(p)).await;
                            continue;
                        }
                        Message::Close(_) => {
                            if setup_saw_idle && setup_replied {
                                break;
                            }
                            if !received_any_jupyter_frame {
                                if let Some(existing_kid) = reused_candidate.take() {
                                    match self.probe_existing_kernel_status(&existing_kid).await {
                                        Ok(StatusCode::NOT_FOUND) => {
                                            self.kernel_id = None;
                                            continue 'kernel_attempt;
                                        }
                                        Ok(StatusCode::UNAUTHORIZED) => {
                                            bail!(
                                                "HTTP 401: Runtime proxy token expired or invalid"
                                            );
                                        }
                                        Ok(_) | Err(_) => {}
                                    }
                                }
                            }
                            bail!("Kernel WebSocket closed unexpectedly during preflight setup.");
                        }
                        _ => continue,
                    };

                    received_any_jupyter_frame = true;
                    let msg_type = msg["header"]["msg_type"].as_str().unwrap_or("");
                    let parent_id = msg["parent_header"]["msg_id"].as_str().unwrap_or("");

                    if msg_type == "status" {
                        let state = msg["content"]["execution_state"].as_str().unwrap_or("");
                        if matches!(state, "dead" | "restarting") {
                            if state == "dead" {
                                self.kernel_id = None;
                            }
                            bail!("Kernel {state} before code finished.");
                        }
                    }

                    if parent_id != setup_msg_id {
                        continue;
                    }

                    match msg_type {
                        "status" => {
                            if msg["content"]["execution_state"].as_str() == Some("idle") {
                                setup_saw_idle = true;
                            }
                        }
                        "execute_reply" => {
                            if msg["content"]["status"].as_str() == Some("error") {
                                let ename = msg["content"]["ename"].as_str().unwrap_or("Error");
                                let evalue = msg["content"]["evalue"].as_str().unwrap_or("");
                                let _ = ws.close(None).await;
                                bail!("Kernel preflight setup failed ({ename}: {evalue})");
                            }
                            setup_replied = true;
                        }
                        _ => {}
                    }
                }
            }

            let effective_code: std::borrow::Cow<'_, str> = match cold_prelude {
                Some(pre) if created_fresh_kernel && !pre.is_empty() => {
                    std::borrow::Cow::Owned(format!("{pre}\n{code}"))
                }
                _ => std::borrow::Cow::Borrowed(code),
            };

            let (msg_id, exec_msg) = self.make_jupyter_msg(
                "shell",
                "execute_request",
                json!({
                    "code": effective_code,
                    "silent": false,
                    "store_history": true,
                    "user_expressions": {},
                    "allow_stdin": allow_stdin,
                    "stop_on_error": true,
                }),
                json!({}),
            );

            if let Err(send_err) = ws.send(Message::Text(exec_msg.to_string())).await {
                if !received_any_jupyter_frame {
                    if let Some(existing_kid) = reused_candidate.take() {
                        match self.probe_existing_kernel_status(&existing_kid).await {
                            Ok(StatusCode::NOT_FOUND) => {
                                self.kernel_id = None;
                                continue 'kernel_attempt;
                            }
                            Ok(StatusCode::UNAUTHORIZED) => {
                                bail!("HTTP 401: Runtime proxy token expired or invalid");
                            }
                            Ok(_) | Err(_) => {}
                        }
                    }
                }
                return Err(send_err)
                    .context("Failed sending execute_request to Jupyter kernel WebSocket");
            }

            let retained_stream_cap = if on_output.is_some() {
                Some(MAX_RETAINED_STREAM_OUTPUT_BYTES)
            } else {
                None
            };
            let mut retained_stream_bytes = 0usize;
            let mut stream_truncated = false;
            let mut outputs: Vec<Value> = Vec::new();
            let mut saw_idle = false;
            let mut reply_content: Option<Value> = None;
            let mut idle_deadline = timeout_dur.map(|d| tokio::time::Instant::now() + d);
            let mut ping_tick = tokio::time::interval(self.ws_ping_interval);
            ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let _ = ping_tick.tick().await;

            loop {
                if saw_idle && reply_content.is_some() {
                    break;
                }

                let next_frame = tokio::select! {
                    frame = ws.next() => frame,
                    _ = async {
                        match idle_deadline {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        let dur = timeout_dur.unwrap_or_default();
                        let _ = ws.close(None).await;
                        bail!(
                            "Timeout waiting for kernel output: no message for {:.0}s. Use --timeout 0 to disable.",
                            dur.as_secs_f64()
                        );
                    }
                    _ = ping_tick.tick() => {
                        let _ = ws.send(Message::Ping(Vec::new())).await;
                        continue;
                    }
                };

                let Some(frame_res) = next_frame else {
                    if !received_any_jupyter_frame {
                        if let Some(existing_kid) = reused_candidate.take() {
                            match self.probe_existing_kernel_status(&existing_kid).await {
                                Ok(StatusCode::NOT_FOUND) => {
                                    self.kernel_id = None;
                                    continue 'kernel_attempt;
                                }
                                Ok(StatusCode::UNAUTHORIZED) => {
                                    bail!("HTTP 401: Runtime proxy token expired or invalid");
                                }
                                Ok(_) | Err(_) => {}
                            }
                        }
                    }
                    bail!("Kernel WebSocket closed unexpectedly before execution completed.");
                };

                let raw_frame = match frame_res {
                    Ok(f) => f,
                    Err(frame_err) => {
                        // Colab's outer `colab-runtime-proxy` completes `101 Switching Protocols`
                        // before inner Jupyter Tornado rejects `/api/kernels/{id}/channels` with
                        // `404`, aborting the TLS socket with 0 Jupyter frames. Probe REST status
                        // ONLY when 0 frames were received and transition strictly on `HTTP 404`.
                        if !received_any_jupyter_frame {
                            if let Some(existing_kid) = reused_candidate.take() {
                                match self.probe_existing_kernel_status(&existing_kid).await {
                                    Ok(StatusCode::NOT_FOUND) => {
                                        self.kernel_id = None;
                                        continue 'kernel_attempt;
                                    }
                                    Ok(StatusCode::UNAUTHORIZED) => {
                                        bail!("HTTP 401: Runtime proxy token expired or invalid");
                                    }
                                    Ok(_) | Err(_) => {}
                                }
                            }
                        }
                        return Err(frame_err).context("Jupyter kernel WebSocket stream error");
                    }
                };

                let msg: Value = match raw_frame {
                    Message::Text(t) => match serde_json::from_str(&t) {
                        Ok(v) => v,
                        Err(_) => continue,
                    },
                    Message::Binary(b) => match decode_jupyter_ws_binary_frame(&b) {
                        Some(v) => v,
                        None => continue,
                    },
                    Message::Ping(p) => {
                        let _ = ws.send(Message::Pong(p)).await;
                        continue;
                    }
                    Message::Close(_) => {
                        if saw_idle && reply_content.is_some() {
                            break;
                        }
                        if !received_any_jupyter_frame {
                            if let Some(existing_kid) = reused_candidate.take() {
                                match self.probe_existing_kernel_status(&existing_kid).await {
                                    Ok(StatusCode::NOT_FOUND) => {
                                        self.kernel_id = None;
                                        continue 'kernel_attempt;
                                    }
                                    Ok(StatusCode::UNAUTHORIZED) => {
                                        bail!("HTTP 401: Runtime proxy token expired or invalid");
                                    }
                                    Ok(_) | Err(_) => {}
                                }
                            }
                        }
                        bail!("Kernel WebSocket closed unexpectedly before execution completed.");
                    }
                    _ => continue,
                };

                if !received_any_jupyter_frame {
                    received_any_jupyter_frame = true;
                }
                if let Some(dur) = timeout_dur {
                    idle_deadline = Some(tokio::time::Instant::now() + dur);
                }

                let msg_type = msg["header"]["msg_type"].as_str().unwrap_or("");
                let parent_id = msg["parent_header"]["msg_id"].as_str().unwrap_or("");

                // Intercept Colab DriveFS ephemeral credential requests (`colab drivemount`)
                if msg_type == "colab_request"
                    && msg["content"]["request"]["authType"].as_str() == Some("dfs_ephemeral")
                {
                    let colab_msg_id = msg["metadata"]["colab_msg_id"].clone();
                    if let Some((colab_client, endpoint)) = drive_hook_ctx {
                        if let Err(err) = colab_client.propagate_drive_credentials(endpoint).await {
                            let _ = ws.close(None).await;
                            return Err(err);
                        }
                    }
                    let (_, reply) = self.make_jupyter_msg(
                        "stdin",
                        "input_reply",
                        json!({
                            "value": {
                                "type": "colab_reply",
                                "colab_msg_id": colab_msg_id,
                            }
                        }),
                        msg["header"].clone(),
                    );
                    ws.send(Message::Text(reply.to_string())).await?;
                    continue;
                }

                // Detect dead/restarting kernel announcements (which have no parent_id)
                if msg_type == "status" {
                    let state = msg["content"]["execution_state"].as_str().unwrap_or("");
                    if matches!(state, "dead" | "restarting") {
                        if state == "dead" {
                            self.kernel_id = None;
                        }
                        bail!("Kernel {state} before code finished.");
                    }
                }

                if parent_id != msg_id {
                    continue;
                }

                match msg_type {
                    "stream" => {
                        let stream_name = msg["content"]["name"].as_str().unwrap_or("stdout");
                        let chunk_text = msg["content"]["text"].as_str().unwrap_or("");
                        if let Some(cb) = on_output.as_mut() {
                            let live_out = json!({
                                "output_type": "stream",
                                "name": stream_name,
                                "text": chunk_text,
                            });
                            cb(&live_out);
                        }
                        append_retained_stream_output(
                            &mut outputs,
                            stream_name,
                            chunk_text,
                            &mut retained_stream_bytes,
                            retained_stream_cap,
                            &mut stream_truncated,
                        );
                    }
                    "display_data" | "execute_result" => {
                        let out = json!({
                            "output_type": msg_type,
                            "data": msg["content"]["data"].clone(),
                            "metadata": msg["content"]["metadata"].clone(),
                        });
                        if let Some(cb) = on_output.as_mut() {
                            cb(&out);
                        }
                        outputs.push(out);
                    }
                    "error" => {
                        let out = json!({
                            "output_type": "error",
                            "ename": msg["content"]["ename"].as_str().unwrap_or("Error"),
                            "evalue": msg["content"]["evalue"].as_str().unwrap_or(""),
                            "traceback": msg["content"]["traceback"].clone(),
                        });
                        if let Some(cb) = on_output.as_mut() {
                            cb(&out);
                        }
                        outputs.push(out);
                    }
                    "input_request" if allow_stdin => {
                        let prompt = msg["content"]["prompt"].as_str().unwrap_or("");
                        print!("{prompt}");
                        io::stdout().flush()?;
                        let mut stdin_guard = shared_stdin_slot().lock().await;
                        if stdin_guard.is_none() {
                            *stdin_guard = Some(tokio::task::spawn_blocking(
                                || -> io::Result<(usize, String)> {
                                    let mut line = String::new();
                                    let n = io::stdin().read_line(&mut line)?;
                                    Ok((n, line))
                                },
                            ));
                        }

                        let (n_read, line) = loop {
                            let fut = stdin_guard.as_mut().expect("stdin_guard populated above");
                            tokio::select! {
                                res = fut => {
                                    let _ = stdin_guard.take();
                                    break res.context("stdin reader task failed")??;
                                }
                                maybe_ws = ws.next() => {
                                    match maybe_ws {
                                        Some(Ok(Message::Ping(p))) => {
                                            let _ = ws.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Close(_))) | None => {
                                            bail!("Kernel WebSocket closed while waiting for stdin.");
                                        }
                                        _ => {}
                                    }
                                }
                                _ = ping_tick.tick() => {
                                    let _ = ws.send(Message::Ping(Vec::new())).await;
                                }
                            }
                        };
                        drop(stdin_guard);
                        if n_read == 0 {
                            let _ = ws.close(None).await;
                            bail!("Kernel requested input, but stdin is closed.");
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        let (_, reply) = self.make_jupyter_msg(
                            "stdin",
                            "input_reply",
                            json!({ "value": trimmed }),
                            msg["header"].clone(),
                        );
                        ws.send(Message::Text(reply.to_string())).await?;
                        if let Some(dur) = timeout_dur {
                            idle_deadline = Some(tokio::time::Instant::now() + dur);
                        }
                    }
                    "input_request" => {
                        let _ = ws.close(None).await;
                        bail!(
                        "Kernel requested interactive stdin input (`input()`), which is disabled in non-interactive execution."
                    );
                    }
                    "status" => {
                        if msg["content"]["execution_state"].as_str() == Some("idle") {
                            saw_idle = true;
                        }
                    }
                    "execute_reply" => {
                        reply_content = Some(msg["content"].clone());
                    }
                    _ => {}
                }
            }

            let _ = ws.close(None).await;
            let _ = ws.flush().await;
            let _ = tokio::time::timeout(Duration::from_millis(120), async {
                while let Some(Ok(frame)) = ws.next().await {
                    if matches!(frame, Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
            break 'kernel_attempt (outputs, reply_content);
        };

        let mut outputs = outputs;

        if let Some(rc) = reply_content {
            if rc["status"].as_str() == Some("error") {
                let has_err = outputs
                    .iter()
                    .any(|o| o["output_type"].as_str() == Some("error"));
                if !has_err {
                    let synth = json!({
                        "output_type": "error",
                        "ename": rc["ename"].as_str().unwrap_or("Error"),
                        "evalue": rc["evalue"].as_str().unwrap_or("Unknown error"),
                        "traceback": rc["traceback"].clone(),
                    });
                    if let Some(cb) = on_output.as_mut() {
                        cb(&synth);
                    }
                    outputs.push(synth);
                }
            }
        }

        Ok(outputs)
    }
}

pub fn is_terminal_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(http_err) = cause.downcast_ref::<HttpStatusError>() {
            if matches!(
                http_err.status,
                Some(StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED)
            ) {
                return true;
            }
        }
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if matches!(
                req_err.status(),
                Some(StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED)
            ) {
                return true;
            }
        }
    }
    let s = err.to_string();
    s.contains("HTTP 404") || s.contains("HTTP 401")
}

pub fn is_unauthorized_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(http_err) = cause.downcast_ref::<HttpStatusError>() {
            if http_err.status == Some(StatusCode::UNAUTHORIZED) {
                return true;
            }
        }
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.status() == Some(StatusCode::UNAUTHORIZED) {
                return true;
            }
        }
    }
    let s = err.to_string();
    s.contains("HTTP 401") || s.contains("401 Unauthorized")
}

pub fn is_system_exit(out: &Value) -> bool {
    out["output_type"].as_str() == Some("error") && out["ename"].as_str() == Some("SystemExit")
}

pub fn exit_code_from_outputs(outputs: &[Value]) -> i32 {
    let mut code = 0;
    for out in outputs {
        if out["output_type"].as_str() != Some("error") {
            continue;
        }
        if is_system_exit(out) {
            let evalue = out["evalue"].as_str().unwrap_or("").trim();
            let ec = if matches!(evalue, "" | "None" | "0") {
                0
            } else {
                evalue.parse::<i32>().unwrap_or(1)
            };
            if ec != 0 {
                code = ec;
            }
        } else {
            return 1;
        }
    }
    code
}

pub fn render_output_item(out: &Value, output_image: Option<&Path>, script_mode: bool) {
    if script_mode && is_system_exit(out) {
        let evalue = out["evalue"].as_str().unwrap_or("").trim();
        if !matches!(evalue, "" | "None") && evalue.parse::<i32>().is_err() {
            eprintln!("{evalue}");
        }
        return;
    }

    match out["output_type"].as_str().unwrap_or("") {
        "stream" => {
            let text = out["text"].as_str().unwrap_or("");
            if out["name"].as_str() == Some("stderr") {
                eprint!("{text}");
                let _ = io::stderr().flush();
            } else {
                print!("{text}");
                let _ = io::stdout().flush();
            }
        }
        "display_data" | "execute_result" => {
            let data = &out["data"];
            let mut img_saved = false;
            for (mime, ext) in [("image/png", "png"), ("image/jpeg", "jpg")] {
                if let Some(b64_str) = data.get(mime).and_then(|v| v.as_str()) {
                    if let Ok(bytes) = B64.decode(b64_str.trim()) {
                        // Chunked Kitty inline graphics (<= 4096 base64 bytes per APC frame) when stdout is a TTY
                        if io::stdout().is_terminal() && mime == "image/png" {
                            let seq = format_kitty_png_chunks(b64_str);
                            if !seq.is_empty() {
                                print!("\n{seq}\n");
                                let _ = io::stdout().flush();
                            }
                        }
                        if let Some(target) = output_image {
                            let _ = std::fs::write(target, &bytes);
                            println!("\n[Image saved to: {}]", target.display());
                        } else if let Ok(mut tmp) = tempfile::Builder::new()
                            .suffix(&format!(".{ext}"))
                            .tempfile()
                        {
                            let _ = tmp.write_all(&bytes);
                            if let Ok((_, path)) = tmp.keep() {
                                println!("\n[Image saved to: {}]", path.display());
                            }
                        }
                        img_saved = true;
                        break;
                    }
                }
            }

            let text_opt = data
                .get("text/markdown")
                .or_else(|| data.get("text/plain"))
                .or_else(|| data.get("text/html"))
                .and_then(|v| v.as_str());

            if let Some(txt) = text_opt {
                if img_saved
                    && (txt.contains("<IPython.core.display.Image") || txt.contains("<Figure size"))
                {
                    return;
                }
                println!("{txt}");
            }
        }
        "error" => {
            if let Some(tb) = out["traceback"].as_array() {
                let joined: String = tb.iter().filter_map(|v| v.as_str()).collect();
                if !joined.is_empty() {
                    eprintln!("{joined}");
                    return;
                }
            }
            let ename = out["ename"].as_str().unwrap_or("Error");
            let evalue = out["evalue"].as_str().unwrap_or("");
            eprintln!("{ename}: {evalue}");
        }
        _ => {}
    }
}

fn push_coalesced_stream_chunk(outputs: &mut Vec<Value>, stream_name: &str, text: &str) {
    if text.is_empty() && !outputs.is_empty() {
        return;
    }
    if let Some(last) = outputs.last_mut() {
        if last.get("output_type").and_then(Value::as_str) == Some("stream")
            && last.get("name").and_then(Value::as_str) == Some(stream_name)
        {
            if let Some(Value::String(existing)) = last.get_mut("text") {
                existing.push_str(text);
                return;
            }
        }
    }
    outputs.push(json!({
        "output_type": "stream",
        "name": stream_name,
        "text": text,
    }));
}

fn append_retained_stream_output(
    outputs: &mut Vec<Value>,
    stream_name: &str,
    chunk_text: &str,
    retained_bytes: &mut usize,
    cap_bytes: Option<usize>,
    truncated: &mut bool,
) {
    let Some(max_bytes) = cap_bytes else {
        push_coalesced_stream_chunk(outputs, stream_name, chunk_text);
        *retained_bytes = retained_bytes.saturating_add(chunk_text.len());
        return;
    };

    if *truncated {
        return;
    }

    let remaining = max_bytes.saturating_sub(*retained_bytes);
    if chunk_text.len() <= remaining {
        push_coalesced_stream_chunk(outputs, stream_name, chunk_text);
        *retained_bytes += chunk_text.len();
    } else {
        let mut cut = remaining;
        while cut > 0 && !chunk_text.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut > 0 {
            push_coalesced_stream_chunk(outputs, stream_name, &chunk_text[..cut]);
            *retained_bytes += cut;
        }
        let marker = format!(
            "\n[... stream output truncated in retained history at {max_bytes} bytes ...]\n"
        );
        push_coalesced_stream_chunk(outputs, stream_name, &marker);
        *truncated = true;
    }
}

fn parse_jupyter_frame_slices(slices: &[&[u8]]) -> Option<Value> {
    if slices.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_slice::<Value>(slices[0]) {
        if val.get("header").is_some() {
            return Some(val);
        }
    }
    // Fallback for split ZMQ frame layout: `[channel,] header, parent_header, metadata, content, ...`
    if slices.len() >= 4 {
        let (channel, start_idx) = if slices.len() >= 5
            && !slices[0]
                .iter()
                .copied()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| b == b'{')
        {
            (
                std::str::from_utf8(slices[0]).ok().unwrap_or("iopub"),
                1usize,
            )
        } else {
            ("iopub", 0usize)
        };
        if slices.len() >= start_idx + 4 {
            let header: Value = serde_json::from_slice(slices[start_idx]).ok()?;
            if header.get("msg_type").is_some() {
                let parent_header: Value = serde_json::from_slice(slices[start_idx + 1]).ok()?;
                let metadata: Value = serde_json::from_slice(slices[start_idx + 2]).ok()?;
                let content: Value = serde_json::from_slice(slices[start_idx + 3]).ok()?;
                return Some(json!({
                    "channel": channel,
                    "header": header,
                    "parent_header": parent_header,
                    "metadata": metadata,
                    "content": content,
                }));
            }
        }
    }
    None
}

/// Decodes a Jupyter WebSocket binary frame (`u32` BE or `u64` LE/BE offset table + JSON envelope + raw buffers,
/// split ZMQ parts, or raw UTF-8 JSON bytes).
fn decode_jupyter_ws_binary_frame(bytes: &[u8]) -> Option<Value> {
    let trimmed = {
        let start = bytes.iter().position(|b| !b.is_ascii_whitespace())?;
        &bytes[start..]
    };
    if trimmed.first() == Some(&b'{') {
        if let Ok(val) = serde_json::from_slice::<Value>(trimmed) {
            return Some(val);
        }
    }

    // 1. Standard `jupyter_server` v1 binary protocol: 4-byte BE u32 count `n`, then `n` 4-byte BE u32 offsets
    if bytes.len() >= 8 {
        let n = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        if (1..=4096).contains(&n) {
            if let Some(table_len) = 4usize.checked_mul(n + 1) {
                if table_len <= bytes.len() {
                    let mut offsets = Vec::with_capacity(n);
                    let mut valid = true;
                    for i in 0..n {
                        let base = 4 * (i + 1);
                        let off = u32::from_be_bytes([
                            bytes[base],
                            bytes[base + 1],
                            bytes[base + 2],
                            bytes[base + 3],
                        ]) as usize;
                        if (i == 0 && off != table_len)
                            || off > bytes.len()
                            || offsets.last().is_some_and(|&prev| off < prev)
                        {
                            valid = false;
                            break;
                        }
                        offsets.push(off);
                    }
                    if valid {
                        let mut slices = Vec::with_capacity(n);
                        for i in 0..n {
                            let end = offsets.get(i + 1).copied().unwrap_or(bytes.len());
                            slices.push(&bytes[offsets[i]..end]);
                        }
                        if let Some(v) = parse_jupyter_frame_slices(&slices) {
                            return Some(v);
                        }
                    }
                }
            }
        }
    }

    // 2. 8-byte u64 offset table (LE or BE) used by newer Jupyter binary wire implementations
    if bytes.len() >= 16 {
        for little_endian in [true, false] {
            let read_u64 = |slice: &[u8]| -> u64 {
                let arr: [u8; 8] = slice.try_into().unwrap();
                if little_endian {
                    u64::from_le_bytes(arr)
                } else {
                    u64::from_be_bytes(arr)
                }
            };
            let n_u64 = read_u64(&bytes[0..8]);
            if !(1..=4096).contains(&n_u64) {
                continue;
            }
            let n = n_u64 as usize;
            let Some(table_len) = 8usize.checked_mul(n + 1) else {
                continue;
            };
            if table_len > bytes.len() {
                continue;
            }
            let mut offsets = Vec::with_capacity(n);
            let mut valid = true;
            for i in 0..n {
                let base = 8 * (i + 1);
                let Ok(off) = usize::try_from(read_u64(&bytes[base..base + 8])) else {
                    valid = false;
                    break;
                };
                if (i == 0 && off != table_len)
                    || off > bytes.len()
                    || offsets.last().is_some_and(|&prev| off < prev)
                {
                    valid = false;
                    break;
                }
                offsets.push(off);
            }
            if valid {
                let mut slices = Vec::with_capacity(n);
                for i in 0..n {
                    let end = offsets.get(i + 1).copied().unwrap_or(bytes.len());
                    slices.push(&bytes[offsets[i]..end]);
                }
                if let Some(v) = parse_jupyter_frame_slices(&slices) {
                    return Some(v);
                }
            }
        }
    }

    None
}

/// Formats a base64-encoded PNG into Kitty graphics APC escape sequences (`<= 4096` bytes per chunk).
fn format_kitty_png_chunks(b64_raw: &str) -> String {
    let clean: String = b64_raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return String::new();
    }
    if clean.len() <= KITTY_CHUNK_SIZE {
        return format!("\x1b_Ga=T,f=100;{clean}\x1b\\");
    }
    let chunks: Vec<&[u8]> = clean.as_bytes().chunks(KITTY_CHUNK_SIZE).collect();
    let last_idx = chunks.len() - 1;
    let mut out = String::with_capacity(clean.len() + chunks.len() * 18);
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let part = std::str::from_utf8(chunk).unwrap_or("");
        let more = if idx < last_idx { 1 } else { 0 };
        if idx == 0 {
            out.push_str(&format!("\x1b_Ga=T,f=100,m={more};{part}\x1b\\"));
        } else {
            out.push_str(&format!("\x1b_Gm={more};{part}\x1b\\"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_error_detector_matches_http_401_404_without_false_positive_substrings() {
        assert!(is_terminal_error(&anyhow::anyhow!(
            "HTTP 401: Runtime proxy token expired or invalid"
        )));
        assert!(is_terminal_error(&anyhow::anyhow!(
            "HTTP 404: Runtime session lost"
        )));
        assert!(!is_terminal_error(&anyhow::anyhow!(
            "Timeout waiting for kernel output: no message for 404s. Use --timeout 0 to disable."
        )));
        assert!(!is_terminal_error(&anyhow::anyhow!(
            "Connection refused on 127.0.0.1:14040"
        )));
    }

    #[test]
    fn binary_ws_decoder_handles_u32_be_u64_le_split_zmq_and_raw_binary_buffers() {
        let envelope = json!({
            "channel": "iopub",
            "header": { "msg_type": "stream", "msg_id": "m1" },
            "parent_header": { "msg_id": "p1" },
            "metadata": {},
            "content": { "name": "stdout", "text": "hello binary\n" }
        });
        let json_bytes = serde_json::to_vec(&envelope).unwrap();
        let raw_non_utf8_buf: &[u8] = &[0xff, 0xfe, 0x00, 0x80, 0x99];

        // 1. jupyter_server 4-byte BE u32 offset table with trailing non-UTF8 buffer
        let n_u32 = 2u32;
        let off0_u32 = 4 * (n_u32 + 1);
        let off1_u32 = off0_u32 + (json_bytes.len() as u32);
        let mut frame_u32 = Vec::new();
        frame_u32.extend_from_slice(&n_u32.to_be_bytes());
        frame_u32.extend_from_slice(&off0_u32.to_be_bytes());
        frame_u32.extend_from_slice(&off1_u32.to_be_bytes());
        frame_u32.extend_from_slice(&json_bytes);
        frame_u32.extend_from_slice(raw_non_utf8_buf);

        let parsed_u32 = decode_jupyter_ws_binary_frame(&frame_u32).expect("u32 BE binary frame");
        assert_eq!(parsed_u32["header"]["msg_type"], "stream");
        assert_eq!(parsed_u32["content"]["text"], "hello binary\n");

        // 2. 8-byte LE u64 offset table with trailing non-UTF8 buffer
        let n_u64 = 2u64;
        let off0_u64 = 8 * (n_u64 + 1);
        let off1_u64 = off0_u64 + (json_bytes.len() as u64);
        let mut frame_u64 = Vec::new();
        frame_u64.extend_from_slice(&n_u64.to_le_bytes());
        frame_u64.extend_from_slice(&off0_u64.to_le_bytes());
        frame_u64.extend_from_slice(&off1_u64.to_le_bytes());
        frame_u64.extend_from_slice(&json_bytes);
        frame_u64.extend_from_slice(raw_non_utf8_buf);

        let parsed_u64 = decode_jupyter_ws_binary_frame(&frame_u64).expect("u64 LE binary frame");
        assert_eq!(parsed_u64["parent_header"]["msg_id"], "p1");

        // 3. Split ZMQ 5-part binary frame: [channel, header, parent_header, metadata, content]
        let parts: [Vec<u8>; 5] = [
            b"iopub".to_vec(),
            serde_json::to_vec(&json!({"msg_type": "status", "msg_id": "s1"})).unwrap(),
            serde_json::to_vec(&json!({"msg_id": "p1"})).unwrap(),
            b"{}".to_vec(),
            serde_json::to_vec(&json!({"execution_state": "idle"})).unwrap(),
        ];
        let mut split_frame = Vec::new();
        split_frame.extend_from_slice(&(parts.len() as u32).to_be_bytes());
        let mut cur_off = 4 * (parts.len() + 1);
        for p in &parts {
            split_frame.extend_from_slice(&(cur_off as u32).to_be_bytes());
            cur_off += p.len();
        }
        for p in &parts {
            split_frame.extend_from_slice(p);
        }
        let parsed_split =
            decode_jupyter_ws_binary_frame(&split_frame).expect("split ZMQ binary frame");
        assert_eq!(parsed_split["header"]["msg_type"], "status");
        assert_eq!(parsed_split["content"]["execution_state"], "idle");
    }

    #[test]
    fn retained_stream_output_coalesces_same_channel_and_enforces_cap() {
        let mut outputs = Vec::new();
        let mut bytes = 0usize;
        let mut trunc = false;

        append_retained_stream_output(
            &mut outputs,
            "stdout",
            "part 1 ",
            &mut bytes,
            Some(16),
            &mut trunc,
        );
        append_retained_stream_output(
            &mut outputs,
            "stdout",
            "part 2 ",
            &mut bytes,
            Some(16),
            &mut trunc,
        );
        assert_eq!(outputs.len(), 1, "consecutive stdout chunks must coalesce");
        assert_eq!(outputs[0]["text"], "part 1 part 2 ");
        assert!(!trunc);

        append_retained_stream_output(
            &mut outputs,
            "stdout",
            "overflow tail",
            &mut bytes,
            Some(16),
            &mut trunc,
        );
        assert!(trunc);
        assert_eq!(outputs.len(), 1);
        let text = outputs[0]["text"].as_str().unwrap();
        assert!(text.starts_with("part 1 part 2 ov"));
        assert!(text.contains("truncated in retained history at 16 bytes"));
    }

    #[test]
    fn kitty_png_chunker_strips_newlines_and_splits_at_4096_bytes() {
        let small = format_kitty_png_chunks("QUJD\nREVG\r\n");
        assert_eq!(small, "\x1b_Ga=T,f=100;QUJDREVG\x1b\\");

        let large_b64 = "A".repeat(4096) + "\n" + &"B".repeat(512);
        let chunked = format_kitty_png_chunks(&large_b64);
        let expected = format!(
            "\x1b_Ga=T,f=100,m=1;{}\x1b\\\x1b_Gm=0;{}\x1b\\",
            "A".repeat(4096),
            "B".repeat(512)
        );
        assert_eq!(chunked, expected);
    }

    #[tokio::test]
    async fn ws_lifecycle_recovers_on_verified_404_eof_and_fails_closed_on_502_or_alive_drop() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let post_creates = Arc::new(AtomicUsize::new(0));
        let get_probes = Arc::new(AtomicUsize::new(0));
        let post_creates_srv = post_creates.clone();
        let get_probes_srv = get_probes.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let post_creates_srv = post_creates_srv.clone();
                let get_probes_srv = get_probes_srv.clone();
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 1024];
                    let Ok(n) = sock.peek(&mut peek_buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&peek_buf[..n]);
                    let first_line = head.lines().next().unwrap_or("");

                    if first_line.contains("/api/kernels/fresh-kid/channels") {
                        let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                        if let Some(Ok(Message::Text(raw))) = ws.next().await {
                            let req: Value = serde_json::from_str(&raw).unwrap();
                            let code = req["content"]["code"].as_str().unwrap_or("");
                            assert!(
                                code.starts_with("COLD_PRELUDE = 1\n"),
                                "fresh kernel after verified 404 must inject cold prelude"
                            );
                            let parent = req["header"].clone();
                            let stream_msg = json!({
                                "channel": "iopub",
                                "header": { "msg_id": "m1", "msg_type": "stream" },
                                "parent_header": parent,
                                "content": { "name": "stdout", "text": "ok-fresh\n" }
                            });
                            let idle_msg = json!({
                                "channel": "iopub",
                                "header": { "msg_id": "m2", "msg_type": "status" },
                                "parent_header": parent,
                                "content": { "execution_state": "idle" }
                            });
                            let reply_msg = json!({
                                "channel": "shell",
                                "header": { "msg_id": "m3", "msg_type": "execute_reply" },
                                "parent_header": parent,
                                "content": { "status": "ok" }
                            });
                            ws.send(Message::Text(stream_msg.to_string()))
                                .await
                                .unwrap();
                            ws.send(Message::Text(idle_msg.to_string())).await.unwrap();
                            ws.send(Message::Text(reply_msg.to_string())).await.unwrap();
                        }
                        return;
                    }

                    if first_line.contains("/api/kernels/proxy101-dead-kid/channels")
                        || first_line.contains("/api/kernels/proxy101-alive-kid/channels")
                    {
                        // Simulate Colab's outer `colab-runtime-proxy` completing `101 Switching
                        // Protocols`, receiving `execute_request`, and dropping the socket with
                        // 0 Jupyter frames when inner Tornado rejects `/channels` (or network drops).
                        let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                        let _ = ws.next().await;
                        drop(ws);
                        return;
                    }

                    let mut raw_req = vec![0u8; 4096];
                    let _ = sock.read(&mut raw_req).await;

                    if first_line.contains("/api/kernels/dead-eof-kid/channels")
                        || first_line.contains("/api/kernels/alive-drop-kid/channels")
                    {
                        // Simulate GFE/edge proxy dropping connection abruptly without HTTP status.
                        drop(sock);
                    } else if first_line.contains("/api/kernels/bad-gw-kid/channels") {
                        let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /api/kernels/dead-eof-kid")
                        || first_line.starts_with("GET /api/kernels/proxy101-dead-kid")
                    {
                        get_probes_srv.fetch_add(1, Ordering::SeqCst);
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /api/kernels/alive-drop-kid")
                        || first_line.starts_with("GET /api/kernels/proxy101-alive-kid")
                    {
                        get_probes_srv.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"id":"alive-kid"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("POST /api/kernels") {
                        post_creates_srv.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"id":"fresh-kid"}"#;
                        let resp = format!(
                            "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let base_url = format!("http://{addr}");
        let http = Client::builder().no_proxy().build().unwrap();

        // 1) Explicit HTTP 502 on WS handshake -> fail closed with 0 GET probes and 0 POST creates.
        let mut rt_502 = ColabRuntime::new(
            http.clone(),
            &base_url,
            "tok",
            Some("bad-gw-kid".to_string()),
            None,
        );
        assert!(rt_502
            .execute_code_with_cold_prelude(
                Some("COLD_PRELUDE = 1"),
                "print(1)",
                false,
                Some(5.0),
                None,
                None
            )
            .await
            .is_err());
        assert_eq!(get_probes.load(Ordering::SeqCst), 0);
        assert_eq!(post_creates.load(Ordering::SeqCst), 0);

        // 2) Abrupt WS drop while kernel is alive (GET returns 200) -> fail closed, 0 POST creates.
        let mut rt_alive = ColabRuntime::new(
            http.clone(),
            &base_url,
            "tok",
            Some("alive-drop-kid".to_string()),
            None,
        );
        assert!(rt_alive
            .execute_code_with_cold_prelude(
                Some("COLD_PRELUDE = 1"),
                "print(1)",
                false,
                Some(5.0),
                None,
                None
            )
            .await
            .is_err());
        assert_eq!(get_probes.load(Ordering::SeqCst), 1);
        assert_eq!(post_creates.load(Ordering::SeqCst), 0);
        assert_eq!(rt_alive.kernel_id.as_deref(), Some("alive-drop-kid"));

        // 3) Abrupt WS drop on reaped kernel (GET authoritatively returns 404) -> allocate fresh + cold seed.
        let mut rt_reaped = ColabRuntime::new(
            http.clone(),
            &base_url,
            "tok",
            Some("dead-eof-kid".to_string()),
            None,
        );
        let outs = rt_reaped
            .execute_code_with_cold_prelude(
                Some("COLD_PRELUDE = 1"),
                "print('ok-fresh')",
                false,
                Some(5.0),
                None,
                None,
            )
            .await
            .expect("verified 404 must transition cleanly to fresh kernel");
        assert_eq!(get_probes.load(Ordering::SeqCst), 2);
        assert_eq!(post_creates.load(Ordering::SeqCst), 1);
        assert_eq!(rt_reaped.kernel_id.as_deref(), Some("fresh-kid"));
        assert_eq!(outs[0]["text"], "ok-fresh\n");

        // 4) Proxy completes 101 Switching Protocols then drops with 0 frames while kernel is alive (GET 200) -> fail closed!
        let mut rt_proxy_alive = ColabRuntime::new(
            http.clone(),
            &base_url,
            "tok",
            Some("proxy101-alive-kid".to_string()),
            None,
        );
        assert!(rt_proxy_alive
            .execute_code_with_cold_prelude(
                Some("COLD_PRELUDE = 1"),
                "print(1)",
                false,
                Some(5.0),
                None,
                None
            )
            .await
            .is_err());
        assert_eq!(get_probes.load(Ordering::SeqCst), 3);
        assert_eq!(post_creates.load(Ordering::SeqCst), 1);
        assert_eq!(
            rt_proxy_alive.kernel_id.as_deref(),
            Some("proxy101-alive-kid")
        );

        // 5) Proxy completes 101 Switching Protocols then drops with 0 frames on reaped kernel (GET 404) -> fresh kernel + cold seed!
        let mut rt_proxy_reaped = ColabRuntime::new(
            http,
            &base_url,
            "tok",
            Some("proxy101-dead-kid".to_string()),
            None,
        );
        let outs2 = rt_proxy_reaped
            .execute_code_with_cold_prelude(
                Some("COLD_PRELUDE = 1"),
                "print('ok-fresh')",
                false,
                Some(5.0),
                None,
                None,
            )
            .await
            .expect("post-101 proxy EOF with verified GET 404 must transition cleanly");
        assert_eq!(get_probes.load(Ordering::SeqCst), 4);
        assert_eq!(post_creates.load(Ordering::SeqCst), 2);
        assert_eq!(rt_proxy_reaped.kernel_id.as_deref(), Some("fresh-kid"));
        assert_eq!(outs2[0]["text"], "ok-fresh\n");

        server.abort();
    }

    #[tokio::test]
    async fn restart_kernel_avoids_double_restart_and_recovers_from_cached_ttl_404() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let restart_hits = Arc::new(AtomicUsize::new(0));
        let create_hits = Arc::new(AtomicUsize::new(0));
        let r_srv = Arc::clone(&restart_hits);
        let c_srv = Arc::clone(&create_hits);

        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let mut total = 0usize;
                loop {
                    let n = sock.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let line = String::from_utf8_lossy(&buf[..total])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let (status, body) = if line.contains("/api/kernels/dead-kid/restart") {
                    r_srv.fetch_add(1, Ordering::SeqCst);
                    ("404 Not Found", "{}".to_string())
                } else if line.contains("/api/kernels/unauth-kid/restart") {
                    r_srv.fetch_add(1, Ordering::SeqCst);
                    ("401 Unauthorized", "{}".to_string())
                } else {
                    let idx = c_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        "201 Created",
                        json!({ "id": format!("fresh-r-{idx}") }).to_string(),
                    )
                };
                let pkt = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(pkt.as_bytes()).await;
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let base_url = format!("http://{addr}");

        // 1) kernel_id == None -> creates fresh-r-1 directly with 0 /restart requests
        let mut rt_none = ColabRuntime::new(http.clone(), &base_url, "tok", None, None);
        rt_none.restart_kernel().await.unwrap();
        assert_eq!(rt_none.kernel_id.as_deref(), Some("fresh-r-1"));
        assert_eq!(restart_hits.load(Ordering::SeqCst), 0);
        assert_eq!(create_hits.load(Ordering::SeqCst), 1);

        // 2) kernel_id == Some("dead-kid") -> hits /restart directly (404), transitions to fresh-r-2
        let mut rt_dead = ColabRuntime::new(
            http.clone(),
            &base_url,
            "tok",
            Some("dead-kid".to_string()),
            None,
        );
        rt_dead.restart_kernel().await.unwrap();
        assert_eq!(rt_dead.kernel_id.as_deref(), Some("fresh-r-2"));
        assert_eq!(restart_hits.load(Ordering::SeqCst), 1);
        assert_eq!(create_hits.load(Ordering::SeqCst), 2);

        // 3) 401 on /restart surfaces standard HTTP 401 unauthorized error
        let mut rt_401 =
            ColabRuntime::new(http, &base_url, "tok", Some("unauth-kid".to_string()), None);
        let err = rt_401.restart_kernel().await.unwrap_err();
        assert!(is_unauthorized_error(&err));
        assert!(is_terminal_error(&err));

        srv.abort();
    }

    #[tokio::test]
    async fn probe_existing_kernel_status_retries_transient_drop_then_classifies_404() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            // Attempt 1: accept and drop TCP stream without sending an HTTP response
            if let Ok((mut s1, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = s1.read(&mut buf).await;
                drop(s1);
            }
            // Attempt 2: return authoritative 404 Not Found
            if let Ok((mut s2, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = s2.read(&mut buf).await;
                let _ = s2
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let rt = ColabRuntime::new(http, &format!("http://{addr}"), "tok", None, None);
        let status = rt.probe_existing_kernel_status("reaped-kid").await.unwrap();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn execute_code_with_setup_coalesces_silent_preflight_and_user_code_on_one_ws() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_handshakes = Arc::new(AtomicUsize::new(0));
        let ws_srv = Arc::clone(&ws_handshakes);

        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            ws_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();

            // 1) Expect silent non-history preflight execute_request first
            let Some(Ok(Message::Text(raw_setup))) = ws.next().await else {
                panic!("missing setup execute_request");
            };
            let setup_req: Value = serde_json::from_str(&raw_setup).unwrap();
            assert_eq!(setup_req["content"]["silent"], true);
            assert_eq!(setup_req["content"]["store_history"], false);
            assert!(setup_req["content"]["code"]
                .as_str()
                .unwrap()
                .contains("os.chdir('/content')"));
            let p1 = setup_req["header"].clone();
            ws.send(Message::Text(
                json!({
                    "channel": "iopub",
                    "header": { "msg_id": "s_noise", "msg_type": "stream" },
                    "parent_header": p1,
                    "content": { "name": "stdout", "text": "hidden-setup-noise\n" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "channel": "iopub",
                    "header": { "msg_id": "s_idle", "msg_type": "status" },
                    "parent_header": p1,
                    "content": { "execution_state": "idle" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "channel": "shell",
                    "header": { "msg_id": "s_rep", "msg_type": "execute_reply" },
                    "parent_header": p1,
                    "content": { "status": "ok" }
                })
                .to_string(),
            ))
            .await
            .unwrap();

            // 2) Expect untouched user code on the exact same WebSocket
            let Some(Ok(Message::Text(raw_user))) = ws.next().await else {
                panic!("missing user execute_request on same WebSocket");
            };
            let user_req: Value = serde_json::from_str(&raw_user).unwrap();
            assert_eq!(user_req["content"]["silent"], false);
            assert_eq!(
                setup_req["header"]["session"],
                user_req["header"]["session"]
            );
            assert_ne!(setup_req["header"]["session"], "sid-1");
            assert_eq!(
                user_req["content"]["code"],
                "from __future__ import annotations\nprint(42)"
            );
            let p2 = user_req["header"].clone();
            ws.send(Message::Text(
                json!({
                    "channel": "iopub",
                    "header": { "msg_id": "u_out", "msg_type": "stream" },
                    "parent_header": p2,
                    "content": { "name": "stdout", "text": "42\n" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "channel": "iopub",
                    "header": { "msg_id": "u_idle", "msg_type": "status" },
                    "parent_header": p2,
                    "content": { "execution_state": "idle" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "channel": "shell",
                    "header": { "msg_id": "u_rep", "msg_type": "execute_reply" },
                    "parent_header": p2,
                    "content": { "status": "ok" }
                })
                .to_string(),
            ))
            .await
            .unwrap();

            // Drain close frame cleanly
            let _ = ws.next().await;
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let mut rt = ColabRuntime::new(
            http,
            &format!("http://{addr}"),
            "tok",
            Some("kid-1".to_string()),
            Some("sid-1".to_string()),
        );
        let mut rendered = Vec::new();
        let mut hook = |out: &Value| rendered.push(out.clone());
        let outs = rt
            .execute_code_with_setup(
                Some("import os; os.chdir('/content')"),
                None,
                "from __future__ import annotations\nprint(42)",
                false,
                Some(5.0),
                Some(&mut hook),
                None,
            )
            .await
            .unwrap();

        assert_eq!(ws_handshakes.load(Ordering::SeqCst), 1);
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["text"], "42\n");
        assert_eq!(rendered.len(), 1);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn connect_channels_ws_retries_stalled_first_handshake_and_succeeds() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let seen_uris = Arc::new(Mutex::new(Vec::<String>::new()));
        let uris_srv = Arc::clone(&seen_uris);

        let srv = tokio::spawn(async move {
            // Attempt 1: accept TCP, capture URI, and stall HTTP 101 Switching Protocols beyond budget
            let (mut stalled_sock, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut req_buf = [0u8; 1024];
            let n = stalled_sock.read(&mut req_buf).await.unwrap_or(0);
            let req_line = String::from_utf8_lossy(&req_buf[..n])
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            uris_srv.lock().unwrap().push(req_line);
            tokio::time::sleep(Duration::from_millis(220)).await;

            // Attempt 2: accept TCP, capture URI, and complete WebSocket upgrade immediately
            let (good_sock, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let uris_cb = Arc::clone(&uris_srv);
            let mut ws = tokio_tungstenite::accept_hdr_async(
                good_sock,
                move |req: &tokio_tungstenite::tungstenite::http::Request<()>, resp| {
                    uris_cb.lock().unwrap().push(req.uri().to_string());
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let _ = ws.close(None).await;
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let mut rt = ColabRuntime::new(
            http,
            &format!("http://{addr}"),
            "tok",
            Some("kid-stall".to_string()),
            Some("sid-stale".to_string()),
        );
        let fast_budgets = [
            Duration::from_millis(120),
            Duration::from_secs(2),
            Duration::from_secs(2),
        ];
        let res = rt
            .connect_channels_ws_with_timeouts("kid-stall", &fast_budgets, false)
            .await
            .unwrap();
        assert!(res.is_ok(), "second WS handshake attempt should succeed");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        assert_ne!(rt.session_id, "sid-stale");
        let captured = seen_uris.lock().unwrap().clone();
        assert_eq!(captured.len(), 2);
        assert!(
            !captured[0].contains(&rt.session_id),
            "retry must rotate session_id so it never collides with stalled attempt 1"
        );
        assert!(
            captured[1].contains(&format!("session_id={}", rt.session_id)),
            "upgraded WS must carry rotated rt.session_id"
        );
        let _ = srv.await;
    }

    #[tokio::test]
    async fn list_kernels_discovers_and_prefers_active_python_kernel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"[{"id":"kid-ir","name":"ir","connections":2,"last_activity":"2026-12-19T11:00:00Z"},{"id":"kid-py-old","name":"python3","connections":0,"last_activity":"2026-12-19T10:00:00Z"},{"id":"kid-py-live","name":"python3","execution_state":"idle","connections":1,"last_activity":"2026-12-19T11:50:00Z"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let rt = ColabRuntime::new(http, &format!("http://{addr}"), "proxy-tok", None, None);
        let kernels = rt.list_kernels().await.unwrap();
        assert_eq!(kernels.len(), 3);
        let best = select_attachable_kernel(&kernels).unwrap();
        assert_eq!(best.id, "kid-py-live");
        let _ = srv.await;
    }

    #[tokio::test]
    async fn ws_keepalive_pings_sustain_quiet_execution_without_resetting_idle_timeout() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        // 1. Quiet execution emits periodic Ping frames and completes cleanly when budget allows.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pings_seen = Arc::new(AtomicUsize::new(0));
        let pings_srv = Arc::clone(&pings_seen);

        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let Some(Ok(Message::Text(raw_req))) = ws.next().await else {
                panic!("expected execute_request");
            };
            let req: Value = serde_json::from_str(&raw_req).unwrap();
            let parent = req["header"].clone();

            while pings_srv.load(Ordering::SeqCst) < 2 {
                if let Some(Ok(Message::Ping(payload))) = ws.next().await {
                    pings_srv.fetch_add(1, Ordering::SeqCst);
                    ws.send(Message::Pong(payload)).await.unwrap();
                }
            }

            ws.send(Message::Text(
                json!({
                    "channel": "iopub",
                    "header": { "msg_id": "m1", "msg_type": "stream" },
                    "parent_header": parent,
                    "content": { "name": "stdout", "text": "pong-sustained\n" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "channel": "iopub",
                    "header": { "msg_id": "m2", "msg_type": "status" },
                    "parent_header": parent,
                    "content": { "execution_state": "idle" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "channel": "shell",
                    "header": { "msg_id": "m3", "msg_type": "execute_reply" },
                    "parent_header": parent,
                    "content": { "status": "ok" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let mut rt = ColabRuntime::new(
            http.clone(),
            &format!("http://{addr}"),
            "tok",
            Some("kid-ping".to_string()),
            Some("sid-ping".to_string()),
        );
        rt.ws_ping_interval = Duration::from_millis(30);
        let outs = rt
            .execute_code("print('hi')", false, Some(2.0), None, None)
            .await
            .unwrap();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["text"], "pong-sustained\n");
        assert!(pings_seen.load(Ordering::SeqCst) >= 2);
        let _ = srv.await;

        // 2. Pong control frames must NOT reset Jupyter kernel output idle_timeout_secs.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let (sock, _) = listener2.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let _ = ws.next().await;
            while let Some(Ok(frame)) = ws.next().await {
                match frame {
                    Message::Ping(p) => {
                        let _ = ws.send(Message::Pong(p)).await;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });

        let mut rt2 = ColabRuntime::new(
            http,
            &format!("http://{addr2}"),
            "tok",
            Some("kid-timeout".to_string()),
            Some("sid-timeout".to_string()),
        );
        rt2.ws_ping_interval = Duration::from_millis(25);
        let err = rt2
            .execute_code("while True: pass", false, Some(0.11), None, None)
            .await
            .expect_err("idle_timeout_secs must still fire despite Pong heartbeats");
        assert!(
            err.to_string()
                .contains("Timeout waiting for kernel output"),
            "unexpected error: {err:#}"
        );
        let _ = srv2.await;
    }
}
