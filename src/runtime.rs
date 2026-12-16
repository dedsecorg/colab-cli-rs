use crate::client::{ColabClient, HttpStatusError, COLAB_CLIENT_AGENT};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, Message},
};
use url::Url;
use uuid::Uuid;

pub struct ColabRuntime {
    http: Client,
    base_url: String,
    token: String,
    pub kernel_id: Option<String>,
    pub session_id: String,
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
        }
    }

    fn kernel_api_url(&self, suffix: &str) -> Result<Url> {
        let mut url = Url::parse(&format!("{}/api/kernels{}", self.base_url, suffix))?;
        url.query_pairs_mut()
            .append_pair("authuser", "0")
            .append_pair("colab-runtime-proxy-token", &self.token);
        Ok(url)
    }

    /// Ensures a remote Jupyter kernel exists (reuses `kernel_id` if alive, or starts a new one).
    pub async fn ensure_kernel(&mut self) -> Result<String> {
        if let Some(existing) = &self.kernel_id {
            let check_url = self.kernel_api_url(&format!("/{existing}"))?;
            let resp = self
                .http
                .get(check_url)
                .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
                .header("X-Colab-Runtime-Proxy-Token", &self.token)
                .send()
                .await
                .map_err(|e| e.without_url())?;

            if resp.status().is_success() {
                return Ok(existing.clone());
            }
            if resp.status() == StatusCode::UNAUTHORIZED {
                bail!("HTTP 401: Runtime proxy token expired or invalid");
            }
        }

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
        let kid = self.ensure_kernel().await?;
        let url = self.kernel_api_url(&format!("/{kid}/restart"))?;
        self.http
            .post(url)
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
            .header("X-Colab-Runtime-Proxy-Token", &self.token)
            .body("{}")
            .send()
            .await
            .map_err(|e| e.without_url())?
            .error_for_status()
            .map_err(|e| e.without_url())?;
        Ok(())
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
        mut on_output: Option<&mut (dyn FnMut(&Value) + Send)>,
        drive_hook_ctx: Option<(&ColabClient, &str)>,
    ) -> Result<Vec<Value>> {
        let kid = self.ensure_kernel().await?;
        let ws_url = self.build_channels_ws_url(&kid)?;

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

        let (mut ws, _) = tokio::time::timeout(Duration::from_secs(25), connect_async(req))
            .await
            .context("Timed out connecting to Jupyter kernel WebSocket (25s)")?
            .context("Failed connecting to Jupyter kernel WebSocket")?;

        let (msg_id, exec_msg) = self.make_jupyter_msg(
            "shell",
            "execute_request",
            json!({
                "code": code,
                "silent": false,
                "store_history": true,
                "user_expressions": {},
                "allow_stdin": allow_stdin,
                "stop_on_error": true,
            }),
            json!({}),
        );

        ws.send(Message::Text(exec_msg.to_string())).await?;

        let timeout_dur = idle_timeout_secs
            .filter(|&secs| secs != 0.0)
            .map(Duration::try_from_secs_f64)
            .transpose()
            .context("Invalid kernel idle timeout")?;

        let mut outputs: Vec<Value> = Vec::new();
        let mut saw_idle = false;
        let mut reply_content: Option<Value> = None;

        loop {
            if saw_idle && reply_content.is_some() {
                break;
            }

            let next_frame = if let Some(dur) = timeout_dur {
                match tokio::time::timeout(dur, ws.next()).await {
                    Ok(frame) => frame,
                    Err(_) => {
                        let _ = ws.close(None).await;
                        bail!(
                           "Timeout waiting for kernel output: no message for {:.0}s. Use --timeout 0 to disable.",
                           dur.as_secs_f64()
                       );
                    }
                }
            } else {
                ws.next().await
            };

            let Some(frame_res) = next_frame else {
                bail!("Kernel WebSocket closed unexpectedly before execution completed.");
            };

            let raw_text = match frame_res? {
                Message::Text(t) => t,
                Message::Binary(b) => {
                    // Fallback in case binary framing is used; extract UTF-8 JSON tail if possible
                    match String::from_utf8(b) {
                        Ok(s) => s,
                        Err(_) => continue,
                    }
                }
                Message::Ping(p) => {
                    let _ = ws.send(Message::Pong(p)).await;
                    continue;
                }
                Message::Close(_) => {
                    if saw_idle && reply_content.is_some() {
                        break;
                    }
                    bail!("Kernel WebSocket closed unexpectedly before execution completed.");
                }
                _ => continue,
            };

            let Ok(msg) = serde_json::from_str::<Value>(&raw_text) else {
                continue;
            };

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
                    bail!("Kernel {state} before code finished.");
                }
            }

            if parent_id != msg_id {
                continue;
            }

            match msg_type {
                "stream" => {
                    let out = json!({
                        "output_type": "stream",
                        "name": msg["content"]["name"].as_str().unwrap_or("stdout"),
                        "text": msg["content"]["text"].as_str().unwrap_or(""),
                    });
                    if let Some(cb) = on_output.as_mut() {
                        cb(&out);
                    }
                    outputs.push(out);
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
                    let mut stdin_fut =
                        tokio::task::spawn_blocking(|| -> io::Result<(usize, String)> {
                            let mut line = String::new();
                            let n = io::stdin().read_line(&mut line)?;
                            Ok((n, line))
                        });

                    let (n_read, line) = loop {
                        tokio::select! {
                            res = &mut stdin_fut => {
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
                        }
                    };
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
                        // Kitty inline graphics when stdout is a TTY
                        if io::stdout().is_terminal() && mime == "image/png" {
                            print!("\n\x1b_Ga=T,f=100;{}\x1b\\\n", b64_str.trim());
                            let _ = io::stdout().flush();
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
}
