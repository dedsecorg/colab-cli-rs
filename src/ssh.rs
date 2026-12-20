use crate::auth::AuthProvider;
use crate::client::COLAB_CLIENT_AGENT;
use crate::runtime::ColabRuntime;
use crate::state::{expand_tilde, SessionState};
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::Value;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{client::IntoClientRequest, error::Error as WsError, http::HeaderValue, Message},
    MaybeTlsStream, WebSocketStream,
};
use url::Url;

const SSH_PATH: &str = "/colab/ssh";
const KEY_TYPES: &[&str] = &["id_ed25519.pub", "id_ecdsa.pub"];
const PUBKEY_HEADER: &str = "X-Colab-Ssh-Pubkey";
const SSH_HOST: &str = "root@colab-runtime";
const DEFAULT_REMOTE_DIR: &str = "/content";

fn extract_first_ssh_pubkey_line(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !trimmed.chars().any(|c| c.is_control()) {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn derive_pubkey_via_keygen(priv_path: &Path) -> std::result::Result<String, i32> {
    if !priv_path.exists() {
        eprintln!(
            "[colab] --identity {}: file not found.",
            priv_path.display()
        );
        return Err(2);
    }
    let out = Command::new("ssh-keygen")
        .args(["-y", "-f"])
        .arg(priv_path)
        .output();

    match out {
        Ok(res) if res.status.success() => {
            let decoded = String::from_utf8_lossy(&res.stdout);
            if let Some(pubkey) = extract_first_ssh_pubkey_line(&decoded) {
                Ok(pubkey)
            } else {
                eprintln!(
                    "[colab] ssh-keygen produced no key for {}.",
                    priv_path.display()
                );
                Err(2)
            }
        }
        Ok(res) => {
            eprintln!(
                "[colab] failed to derive public key from {}: {}",
                priv_path.display(),
                String::from_utf8_lossy(&res.stderr).trim()
            );
            Err(2)
        }
        Err(e) => {
            eprintln!(
                "[colab] failed to invoke ssh-keygen for {}: {e}",
                priv_path.display()
            );
            Err(2)
        }
    }
}

pub fn resolve_pubkey(identity: Option<&str>) -> std::result::Result<String, i32> {
    if let Some(id_str) = identity {
        let expanded = expand_tilde(id_str);
        let (priv_path, pub_path) = if expanded.extension().and_then(|e| e.to_str()) == Some("pub")
        {
            let mut p = expanded.clone();
            p.set_extension("");
            (p, expanded)
        } else {
            let mut pub_p = expanded.clone().into_os_string();
            pub_p.push(".pub");
            (expanded, PathBuf::from(pub_p))
        };

        if pub_path.exists() {
            if let Ok(raw) = fs::read_to_string(&pub_path) {
                if let Some(pk) = extract_first_ssh_pubkey_line(&raw) {
                    return Ok(pk);
                }
            }
        }
        let target = if priv_path.exists() {
            priv_path
        } else {
            PathBuf::from(id_str)
        };
        return derive_pubkey_via_keygen(&target);
    }

    if let Some(home) = dirs::home_dir() {
        let ssh_dir = home.join(".ssh");
        for name in KEY_TYPES {
            let candidate = ssh_dir.join(name);
            if candidate.exists() {
                if let Ok(raw) = fs::read_to_string(&candidate) {
                    if let Some(pk) = extract_first_ssh_pubkey_line(&raw) {
                        return Ok(pk);
                    }
                }
            }
        }
    }

    eprintln!(
        "[colab] no SSH public key found in ~/.ssh/. Run \
       `ssh-keygen -t ed25519` to generate one, or pass --identity."
    );
    Err(2)
}

pub fn build_ssh_ws_url(session: &SessionState, mode: &str) -> Result<String> {
    let valid_mode = match mode {
        "interactive" | "proxy" | "cmd" => mode,
        _ => "proxy",
    };
    let parsed = Url::parse(&session.url)?;
    let scheme = if parsed.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid runtime host in session URL"))?;
    let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path_prefix = parsed.path().trim_end_matches('/');
    let mut ws_url = Url::parse(&format!(
        "{scheme}://{host}{port_part}{path_prefix}{SSH_PATH}"
    ))?;
    ws_url
        .query_pairs_mut()
        .append_pair("colab-runtime-proxy-token", &session.token)
        .append_pair("colab-client-agent", COLAB_CLIENT_AGENT)
        .append_pair("colab-client-agent", &format!("ssh-mode-{valid_mode}"));
    Ok(ws_url.to_string())
}

fn explain_handshake_failure(status: Option<u16>, body: &[u8]) -> String {
    let snippet: String = String::from_utf8_lossy(body)
        .trim()
        .chars()
        .take(200)
        .collect();

    let parse_limit = || -> Option<i64> {
        let v: Value = serde_json::from_slice(body).ok()?;
        if v.get("error")?.as_str()? != "already-active-session" {
            return None;
        }
        let lim = v.get("limit")?.as_i64()?;
        if (1..=5).contains(&lim) {
            Some(lim)
        } else {
            None
        }
    };

    match status {
       Some(400) if snippet.contains("missing pubkey") => {
           "Server rejected request: missing pubkey header.".to_string()
       }
       Some(400) if snippet.contains("unsupported key type") => {
           "Server rejected pubkey: unsupported key type. Accepted key types: \
           ssh-ed25519, ecdsa-sha2-nistp{256,384,521}. RSA keys (ssh-rsa) are NOT \
           accepted. Generate an Ed25519 key with `ssh-keygen -t ed25519`."
               .to_string()
       }
       Some(400) => format!(
           "Server rejected pubkey (HTTP 400): {snippet}. Re-check your key with `ssh-keygen -y -f <key>`."
       ),
       Some(401) => {
           "Authentication failed (HTTP 401): the runtime-proxy token is invalid. \
           The session may have expired - try `colab new`."
               .to_string()
       }
       Some(403) => {
           "Forbidden (HTTP 403): the server refused this request; the runtime-proxy \
           token may lack permission for this action."
               .to_string()
       }
       Some(404) => {
           "Endpoint not found (HTTP 404): this runtime does not expose /colab/ssh. \
           Run `colab new` for a fresh runtime with SSH."
               .to_string()
       }
       Some(429) => {
           if let Some(lim) = parse_limit() {
               format!(
                   "SSH session limit reached (HTTP 429): {lim} of {lim} SSH sessions in use \
                   on this runtime. Close another connection or retry with `--force`."
               )
           } else {
               "Already-active SSH session (HTTP 429): another `colab ssh` is connected. \
               Disconnect it or retry with `--force`."
                   .to_string()
           }
       }
       Some(502) => {
           "Bad gateway (HTTP 502): the runtime's local sshd is unreachable. \
           Try `colab status`, then `colab stop` + `colab new`."
               .to_string()
       }
       None => format!("WebSocket upgrade failed without an HTTP status: {snippet}."),
       Some(code) => format!("WebSocket upgrade rejected (HTTP {code}): {snippet}"),
   }
}

pub(crate) const KILL_STALE_SSHD_PY: &str = r#"def _colab_cli_kill_stale_sshd():
    import subprocess
    _p = subprocess.run(['pgrep', '-o', '-x', 'sshd'], capture_output=True, text=True).stdout.strip()
    if _p:
        subprocess.run(['pkill', '-P', _p], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
_colab_cli_kill_stale_sshd()
del _colab_cli_kill_stale_sshd"#;

pub async fn kill_stale_sshd(http: Client, session: &SessionState) {
    eprintln!("[colab] --force: killing stale SSH sessions...");
    let mut rt = ColabRuntime::new(
        http,
        &session.url,
        &session.token,
        session.kernel_id.clone(),
        session.session_id.clone(),
    );
    let had_kernel = session.kernel_id.is_some();
    let res = rt
        .execute_code(KILL_STALE_SSHD_PY, false, Some(10.0), None, None)
        .await;
    if let Err(e) = res {
        eprintln!("[colab] --force: failed to kill sshd: {e}");
    }
    if !had_kernel && rt.kernel_id.is_some() {
        let _ = rt.shutdown_kernel().await;
    }
}

async fn probe_ssh_proxy_http_status(ws_url: &str) -> Option<u16> {
    let mut parsed = Url::parse(ws_url).ok()?;
    let http_scheme = match parsed.scheme() {
        "wss" => "https",
        "ws" => "http",
        "https" => "https",
        "http" => "http",
        _ => return None,
    };
    let _ = parsed.set_scheme(http_scheme);

    let proxy_token = parsed
        .query_pairs()
        .find(|(k, _)| k == "colab-runtime-proxy-token" || k == "token")
        .map(|(_, v)| v.into_owned());

    let prefix = parsed.path().strip_suffix(SSH_PATH).unwrap_or("");
    parsed.set_path(&format!("{}/api/sessions", prefix.trim_end_matches('/')));
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        qp.append_pair("authuser", "0");
        if let Some(ref tok) = proxy_token {
            qp.append_pair("colab-runtime-proxy-token", tok);
        }
    }

    let mut builder = Client::builder().timeout(std::time::Duration::from_secs(4));
    if matches!(parsed.host_str(), Some("127.0.0.1" | "localhost")) {
        builder = builder.no_proxy();
    }
    let http = builder.build().ok()?;
    let mut req = http
        .get(parsed.as_str())
        .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT);
    if let Some(ref tok) = proxy_token {
        req = req.header("X-Colab-Runtime-Proxy-Token", tok);
    }
    Some(req.send().await.ok()?.status().as_u16())
}

pub(crate) fn classify_post101_outcome(
    received_server_payload: bool,
    stdin_open: bool,
    close_frame: Option<(u16, &str)>,
    transport_err: Option<&str>,
    probed_status: Option<u16>,
) -> std::result::Result<(), String> {
    if !received_server_payload {
        let mut details = Vec::new();
        if let Some((code, reason)) = close_frame {
            if reason.trim().is_empty() {
                details.push(format!("WebSocket closed with code {code}"));
            } else {
                details.push(format!("WebSocket closed with {code} ({})", reason.trim()));
            }
        }
        if let Some(err_txt) = transport_err {
            details.push(format!("transport error: {err_txt}"));
        }
        match probed_status {
            Some(200..=299) => details.push(
                "runtime proxy is reachable, but /colab/ssh closed before sending the SSH banner \
                 (likely active SSH session limit or stopped sshd - retry with `colab ssh --force`)"
                    .to_string(),
            ),
            Some(404) => details.push(
                "Colab runtime not found or unassigned (HTTP 404) - check `colab status` or run `colab new`"
                    .to_string(),
            ),
            Some(st) => details.push(explain_handshake_failure(Some(st), b"")),
            None if details.is_empty() => details.push(
                "remote closed WebSocket stream with 0 bytes before SSH banner".to_string(),
            ),
            None => {}
        }
        return Err(details.join("; "));
    }

    if let Some(err_txt) = transport_err {
        if stdin_open {
            return Err(format!("SSH WebSocket stream interrupted: {err_txt}"));
        }
    }
    Ok(())
}

const SSH_WS_ATTEMPT_TIMEOUTS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(6),
    std::time::Duration::from_secs(9),
    std::time::Duration::from_secs(10),
];
const SSH_WS_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

async fn connect_ssh_ws_with_timeouts(
    req: tokio_tungstenite::tungstenite::http::Request<()>,
    attempt_timeouts: &[std::time::Duration],
) -> std::result::Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, Option<WsError>> {
    let last_idx = attempt_timeouts.len().saturating_sub(1);
    for (attempt, &budget) in attempt_timeouts.iter().enumerate() {
        match tokio::time::timeout(budget, connect_async_with_config(req.clone(), None, true)).await
        {
            Ok(Ok((stream, _))) => return Ok(stream),
            Ok(Err(ws_err)) => return Err(Some(ws_err)),
            Err(_) => {
                if attempt < last_idx {
                    tracing::debug!(
                        "SSH WS handshake timed out after {:?}; retrying on fresh socket...",
                        budget
                    );
                    tokio::time::sleep(SSH_WS_RETRY_BACKOFF).await;
                    continue;
                }
                return Err(None);
            }
        }
    }
    Err(None)
}

/// Runs the bidirectional WebSocket <-> stdin/stdout bridge for `ssh.exe -o ProxyCommand=...`
pub async fn run_proxy_bridge(ws_url: &str, pubkey: &str) -> i32 {
    run_proxy_bridge_io(ws_url, pubkey, tokio::io::stdin(), tokio::io::stdout()).await
}

async fn run_proxy_bridge_io<R, W>(ws_url: &str, pubkey: &str, mut input: R, mut output: W) -> i32
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let Ok(mut req) = ws_url.into_client_request() else {
        eprintln!("[colab] Invalid SSH WebSocket URL.");
        return 1;
    };
    // Colab rejects upgrades carrying an Origin header with HTTP 403.
    req.headers_mut().remove("Origin");
    let Some(clean_pk) = extract_first_ssh_pubkey_line(pubkey) else {
        eprintln!("[colab] Invalid or empty SSH public key.");
        return 1;
    };
    let Ok(pk_val) = HeaderValue::from_str(&clean_pk) else {
        eprintln!("[colab] SSH public key contains invalid HTTP header bytes.");
        return 1;
    };
    req.headers_mut().insert(PUBKEY_HEADER, pk_val);
    req.headers_mut().insert(
        "X-Colab-Client-Agent",
        HeaderValue::from_static(COLAB_CLIENT_AGENT),
    );

    let mut ws_stream = match connect_ssh_ws_with_timeouts(req, &SSH_WS_ATTEMPT_TIMEOUTS).await {
        Ok(stream) => stream,
        Err(Some(WsError::Http(resp))) => {
            let status = Some(resp.status().as_u16());
            let body = resp.body().as_deref().unwrap_or(&[]);
            let msg = explain_handshake_failure(status, body);
            eprintln!("[colab] {msg}");
            return 1;
        }
        Err(Some(e)) => {
            match probe_ssh_proxy_http_status(ws_url).await {
                Some(404) => eprintln!(
                    "[colab] WebSocket connection dropped ({e}): runtime not found (HTTP 404). Check `colab status` or run `colab new`."
                ),
                Some(st) if !(200..300).contains(&st) => {
                    let msg = explain_handshake_failure(Some(st), b"");
                    eprintln!("[colab] {msg} (transport: {e})");
                }
                _ => eprintln!(
                    "[colab] WebSocket connection failed: {e}. Check your network and `colab status`."
                ),
            }
            return 1;
        }
        Err(None) => {
            eprintln!(
                "[colab] WebSocket SSH handshake timed out after 25s. Check your network and `colab status`."
            );
            return 1;
        }
    };

    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let stdin_reader = tokio::spawn(async move {
        let mut buf = [0u8; 16384];
        loop {
            match input.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut ping_tick = tokio::time::interval(std::time::Duration::from_secs(15));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = ping_tick.tick().await;

    let mut stdin_open = true;
    let mut received_server_payload = false;
    let mut close_detail: Option<(u16, String)> = None;
    let mut ws_failure: Option<String> = None;
    let mut drain_deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        tokio::select! {
            maybe_chunk = stdin_rx.recv(), if stdin_open => {
                match maybe_chunk {
                    Some(chunk) => {
                        if let Err(e) = ws_stream.send(Message::Binary(chunk)).await {
                            ws_failure = Some(e.to_string());
                            break;
                        }
                    }
                    None => {
                        stdin_open = false;
                        let _ = ws_stream.send(Message::Close(None)).await;
                        drain_deadline = Some(Box::pin(tokio::time::sleep(
                            std::time::Duration::from_secs(2),
                        )));
                    }
                }
            }
            _ = async {
                if let Some(ref mut dl) = drain_deadline {
                    dl.as_mut().await;
                }
            }, if drain_deadline.is_some() => {
                break;
            }
            maybe_msg = ws_stream.next() => {
                match maybe_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if !data.is_empty() {
                            received_server_payload = true;
                        }
                        if output.write_all(&data).await.is_err() || output.flush().await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if !txt.is_empty() {
                            received_server_payload = true;
                        }
                        if output.write_all(txt.as_bytes()).await.is_err()
                            || output.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(e) = ws_stream.send(Message::Pong(payload)).await {
                            ws_failure = Some(e.to_string());
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame_opt))) => {
                        if let Some(cf) = frame_opt {
                            close_detail = Some((u16::from(cf.code), cf.reason.to_string()));
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        ws_failure = Some(e.to_string());
                        break;
                    }
                    None => break,
                }
            }
            _ = ping_tick.tick(), if stdin_open => {
                if let Err(e) = ws_stream.send(Message::Ping(Vec::new())).await {
                    ws_failure = Some(e.to_string());
                    break;
                }
            }
        }
    }

    stdin_reader.abort();

    let probed = if !received_server_payload {
        probe_ssh_proxy_http_status(ws_url).await
    } else {
        None
    };
    let close_ref = close_detail.as_ref().map(|(c, r)| (*c, r.as_str()));
    if let Err(reason) = classify_post101_outcome(
        received_server_payload,
        stdin_open,
        close_ref,
        ws_failure.as_deref(),
        probed,
    ) {
        eprintln!("[colab] SSH proxy connection dropped: {reason}");
        return 1;
    }

    0
}
/// Detects native Windows OpenSSH (`nul`) vs Git-for-Windows/MSYS `ssh.exe` (`/dev/null`).
fn ssh_null_device() -> &'static str {
    if !cfg!(windows) {
        return "/dev/null";
    }
    if let Ok(ssh_bin) = which::which("ssh") {
        if let Some(bin_dir) = ssh_bin.parent() {
            if bin_dir.join("msys-2.0.dll").exists() || bin_dir.join("cygwin1.dll").exists() {
                return "/dev/null";
            }
        }
    }
    "nul"
}

fn quote_win_cmd_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg.contains([
            ' ', '\t', '"', '\'', '&', '|', '<', '>', '^', '%', '(', ')', ';', '!',
        ])
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[derive(Debug, Clone, Default)]
pub struct ProxyForwardFlags {
    pub oauth_config_path: Option<String>,
    pub use_public_api: Option<bool>,
    pub user: Option<String>,
}

#[allow(dead_code)]
pub fn build_proxy_command_line(
    session_name: &str,
    identity: Option<&str>,
    mode: &str,
    auth_provider: AuthProvider,
    config_path: Option<&Path>,
) -> Result<String> {
    build_proxy_command_line_ext(
        session_name,
        identity,
        mode,
        auth_provider,
        config_path,
        &ProxyForwardFlags::default(),
    )
}

pub fn build_proxy_command_line_ext(
    session_name: &str,
    identity: Option<&str>,
    mode: &str,
    auth_provider: AuthProvider,
    config_path: Option<&Path>,
    extra: &ProxyForwardFlags,
) -> Result<String> {
    crate::state::validate_session_name(session_name)?;
    if identity
        .map(|s| s.chars().any(|c| c.is_control()))
        .unwrap_or(false)
    {
        anyhow::bail!("SSH identity path contains control characters.");
    }
    let exe = std::env::current_exe()?;
    // Forward slashes work cleanly in both native Windows CreateProcessW and Git Bash MSYS sh
    let exe_str = exe.to_string_lossy().replace('\\', "/");

    let mut argv = vec![exe_str];
    if auth_provider != AuthProvider::Oauth2 {
        argv.push("--auth".to_string());
        argv.push(auth_provider.as_str().to_string());
    }
    if let Some(ref user_alias) = extra.user {
        let clean_user = user_alias.trim();
        if !clean_user.is_empty() {
            if clean_user.chars().any(|c| c.is_control()) {
                anyhow::bail!("User account alias contains control characters.");
            }
            argv.push("--user".to_string());
            argv.push(clean_user.to_string());
        }
    }
    if let Some(ref oauth_cfg) = extra.oauth_config_path {
        if oauth_cfg.chars().any(|c| c.is_control()) {
            anyhow::bail!("OAuth client config path contains control characters.");
        }
        argv.push("--client-oauth-config".to_string());
        argv.push(oauth_cfg.replace('\\', "/"));
    }
    match extra.use_public_api {
        Some(true) => argv.push("--public-api".to_string()),
        Some(false) => argv.push("--no-public-api".to_string()),
        None => {}
    }
    if let Some(cfg) = config_path {
        let abs = fs::canonicalize(cfg).unwrap_or_else(|_| cfg.to_path_buf());
        let cfg_str = abs.to_string_lossy().replace('\\', "/");
        if cfg_str.chars().any(|c| c.is_control()) {
            anyhow::bail!("Session config path contains control characters.");
        }
        argv.push("--config".to_string());
        argv.push(cfg_str);
    }
    argv.extend([
        "ssh".to_string(),
        "--proxy-mode".to_string(),
        "-s".to_string(),
        session_name.to_string(),
    ]);
    if let Some(id) = identity {
        argv.push("--identity".to_string());
        argv.push(id.replace('\\', "/"));
    }
    argv.push("--colab-internal-mode".to_string());
    argv.push(mode.to_string());

    Ok(argv
        .iter()
        .map(|a| quote_win_cmd_arg(a))
        .collect::<Vec<_>>()
        .join(" "))
}

fn build_ssh_base_args(proxy_cmd: &str, identity: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "-o".to_string(),
        format!("ProxyCommand={proxy_cmd}"),
        "-o".to_string(),
        "StrictHostKeyChecking=no".to_string(),
        "-o".to_string(),
        format!("UserKnownHostsFile={}", ssh_null_device()),
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        "ControlPath=none".to_string(),
        "-o".to_string(),
        "LogLevel=ERROR".to_string(),
    ];

    if let Some(id) = identity {
        let expanded = expand_tilde(id);
        let ssh_id = if expanded.extension().and_then(|e| e.to_str()) == Some("pub") {
            let mut priv_p = expanded.clone();
            priv_p.set_extension("");
            if priv_p.exists() {
                priv_p
            } else {
                expanded
            }
        } else {
            expanded
        };
        args.push("-i".to_string());
        args.push(ssh_id.to_string_lossy().to_string());
    }
    args
}

fn kill_ssh_pid_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

fn terminate_ssh_child(child: &mut std::process::Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    kill_ssh_pid_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

pub struct MultiplexedTunnelGuard {
    child: std::process::Child,
}

impl MultiplexedTunnelGuard {
    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for MultiplexedTunnelGuard {
    fn drop(&mut self) {
        terminate_ssh_child(&mut self.child);
    }
}

pub fn spawn_multiplexed_tunnel_ssh(
    proxy_cmd: &str,
    identity: Option<&str>,
    local_llm_port: u16,
    remote_llm_port: u16,
    local_pad_port: u16,
    remote_pad_port: u16,
    _remote_bridge_cmd: &str,
) -> Result<MultiplexedTunnelGuard> {
    let mut args = build_ssh_base_args(proxy_cmd, identity);
    args.extend([
        "-q".to_string(),
        "-N".to_string(),
        "-T".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=15".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=4".to_string(),
        "-L".to_string(),
        format!("127.0.0.1:{local_llm_port}:127.0.0.1:{remote_llm_port}"),
        "-L".to_string(),
        format!("127.0.0.1:{local_pad_port}:127.0.0.1:{remote_pad_port}"),
        SSH_HOST.to_string(),
    ]);

    let mut cmd = Command::new("ssh");
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    let child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed spawning multiplexed `ssh` port-forward: {e}"))?;
    Ok(MultiplexedTunnelGuard { child })
}

pub async fn bootstrap_remote_cmd_once(
    proxy_cmd: &str,
    identity: Option<&str>,
    remote_cmd: &str,
    timeout_secs: u64,
) -> Result<()> {
    let mut cmd = make_ssh_tokio_command(proxy_cmd, identity, remote_cmd);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => anyhow::bail!("Remote SSH bootstrap exited with status {status}"),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => {
            if let Some(pid) = child.id() {
                kill_ssh_pid_tree(pid);
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!("Remote SSH bootstrap timed out after {timeout_secs}s")
        }
    }
}
pub fn make_ssh_tokio_command(
    proxy_cmd: &str,
    identity: Option<&str>,
    remote_cmd: &str,
) -> tokio::process::Command {
    let mut args = build_ssh_base_args(proxy_cmd, identity);
    args.push("-T".to_string());
    args.push(SSH_HOST.to_string());
    args.push(remote_cmd.to_string());
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(&args).kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd
}

pub fn spawn_interactive_ssh(proxy_cmd: &str, identity: Option<&str>) -> i32 {
    let mut args = build_ssh_base_args(proxy_cmd, identity);
    args.push("-t".to_string());
    args.push(SSH_HOST.to_string());
    args.push(format!(
        "cd {DEFAULT_REMOTE_DIR} 2>/dev/null; exec ${{SHELL:-/bin/bash}} -l"
    ));

    match Command::new("ssh").args(&args).status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!(
                "[colab] Failed launching `ssh` ({e}). Ensure Windows OpenSSH Client is installed."
            );
            1
        }
    }
}

pub fn quote_posix_shell_word(w: &str) -> String {
    if !w.is_empty()
        && w.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '@' | '=' | '-')
        })
    {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', "'\\''"))
    }
}

pub fn spawn_remote_cmd_ssh(proxy_cmd: &str, identity: Option<&str>, cmd: &[String]) -> i32 {
    let mut args = build_ssh_base_args(proxy_cmd, identity);
    let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    args.push(if is_tty { "-t" } else { "-T" }.to_string());
    args.push(SSH_HOST.to_string());

    let joined = if cmd.len() == 1 {
        cmd[0].clone()
    } else {
        cmd.iter()
            .map(|w| quote_posix_shell_word(w))
            .collect::<Vec<_>>()
            .join(" ")
    };

    args.push(format!("cd {DEFAULT_REMOTE_DIR} 2>/dev/null; {joined}"));

    match Command::new("ssh").args(&args).status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("[colab] Failed launching `ssh` ({e}).");
            1
        }
    }
}

pub struct PortForwardGuard {
    child: std::process::Child,
}

impl PortForwardGuard {
    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for PortForwardGuard {
    fn drop(&mut self) {
        terminate_ssh_child(&mut self.child);
    }
}

pub fn spawn_port_forward_ssh(
    proxy_cmd: &str,
    identity: Option<&str>,
    local_port: u16,
    remote_port: u16,
) -> Result<PortForwardGuard> {
    let mut args = build_ssh_base_args(proxy_cmd, identity);
    args.extend([
        "-N".to_string(),
        "-T".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=15".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=4".to_string(),
        "-L".to_string(),
        format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}"),
        SSH_HOST.to_string(),
    ]);

    let mut cmd = Command::new("ssh");
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    let child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed spawning `ssh` port-forward: {e}"))?;

    Ok(PortForwardGuard { child })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_pubkey_skips_comments_and_extra_lines_and_ws_url_encodes_token() {
        let multi = "# comment line\n\nssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest user@host\nssh-rsa AAAAB3 second\n";
        assert_eq!(
            extract_first_ssh_pubkey_line(multi).as_deref(),
            Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest user@host")
        );

        let s = SessionState {
            name: "vm1".into(),
            token: "tok+with/special=chars&x=1".into(),
            url: "https://example.colab.test:8443/prefix/".into(),
            endpoint: "ep1".into(),
            token_expires_at: None,
            variant: "GPU".into(),
            accelerator: "L4".into(),
            machine_shape: "STANDARD".into(),
            kernel_id: None,
            session_id: None,
            last_execution: None,
            running: None,
            account: None,
        };
        let ws = build_ssh_ws_url(&s, "interactive").unwrap();
        assert!(ws.starts_with("wss://example.colab.test:8443/prefix/colab/ssh?"));
        assert!(ws.contains("tok%2Bwith%2Fspecial%3Dchars%26x%3D1"));

        assert_eq!(
            quote_win_cmd_arg("C:/path&evil/key"),
            "\"C:/path&evil/key\""
        );
        assert_eq!(
            quote_posix_shell_word("print('hi') | cat"),
            "'print('\\''hi'\\'') | cat'"
        );
        assert_eq!(quote_win_cmd_arg(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(quote_win_cmd_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_win_cmd_arg(""), r#""""#);
    }

    #[test]
    fn classify_post101_flags_zero_frame_drops_and_allows_clean_post_banner_eof() {
        let cap_err = classify_post101_outcome(
            false,
            true,
            Some((1008, "already-active-session")),
            None,
            Some(429),
        )
        .expect_err("zero-frame close must return Err");
        assert!(cap_err.contains("1008"));
        assert!(cap_err.contains("HTTP 429"));

        let sshd_err =
            classify_post101_outcome(false, true, None, Some("UnexpectedEof"), Some(200))
                .expect_err("zero-frame EOF must return Err");
        assert!(sshd_err.contains("--force"));

        assert!(
            classify_post101_outcome(true, false, None, Some("UnexpectedEof"), None).is_ok(),
            "trailing TLS EOF after local stdin EOF and valid SSH session should succeed"
        );
    }

    #[tokio::test]
    async fn run_proxy_bridge_io_exits_nonzero_on_zero_frame_drop_and_zero_after_banner() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // 1) WS upgrade completes 101 then immediately closes with 0 payload frames
            let (tcp1, _) = listener.accept().await.unwrap();
            let mut ws1 = tokio_tungstenite::accept_async(tcp1).await.unwrap();
            let _ = ws1
                .send(Message::Close(Some(
                    tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                        reason: "session limit".into(),
                    },
                )))
                .await;

            // 2) Follow-up HTTP probe to GET /api/sessions returns 401 Unauthorized
            let (mut tcp2, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = tcp2.read(&mut req_buf).await;
            let _ = tcp2
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await;

            // 3) Second bridge call sends valid SSH banner then closes cleanly
            let (tcp3, _) = listener.accept().await.unwrap();
            let mut ws3 = tokio_tungstenite::accept_async(tcp3).await.unwrap();
            let _ = ws3
                .send(Message::Binary(b"SSH-2.0-OpenSSH_8.9\r\n".to_vec()))
                .await;
            let _ = ws3.send(Message::Close(None)).await;
        });

        let ws_url = format!("ws://{addr}/colab/ssh?colab-runtime-proxy-token=t1");
        let pk = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest user@host";

        let (in_r1, _in_w1) = tokio::io::duplex(64);
        let (_out_r1, out_w1) = tokio::io::duplex(256);
        assert_eq!(run_proxy_bridge_io(&ws_url, pk, in_r1, out_w1).await, 1);

        let (in_r2, in_w2) = tokio::io::duplex(64);
        drop(in_w2);
        let (mut out_r2, out_w2) = tokio::io::duplex(256);
        assert_eq!(run_proxy_bridge_io(&ws_url, pk, in_r2, out_w2).await, 0);
        let mut banner = Vec::new();
        out_r2.read_to_end(&mut banner).await.unwrap();
        assert_eq!(banner, b"SSH-2.0-OpenSSH_8.9\r\n");

        let _ = srv.await;
    }

    #[tokio::test]
    async fn connect_ssh_ws_retries_stalled_first_handshake_and_succeeds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (_stalled_tcp, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(220)).await;

            let (good_tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(good_tcp).await.unwrap();
            let _ = ws.close(None).await;
        });

        let req = format!("ws://{addr}/colab/ssh")
            .into_client_request()
            .unwrap();
        let budgets = [
            std::time::Duration::from_millis(120),
            std::time::Duration::from_secs(2),
        ];
        let stream = connect_ssh_ws_with_timeouts(req, &budgets).await;
        assert!(
            stream.is_ok(),
            "retry after stalled SSH WS upgrade should succeed"
        );
        let _ = srv.await;
    }

    #[test]
    fn kill_stale_sshd_snippet_preserves_python_block_indentation() {
        let non_empty: Vec<(usize, &str, usize)> = KILL_STALE_SSHD_PY
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
            .map(|(i, l)| (i + 1, l, l.len() - l.trim_start_matches(' ').len()))
            .collect();
        assert!(!non_empty.is_empty());
        for &(line_no, line, indent) in &non_empty {
            assert!(!line.starts_with('\t'), "tab indent on line {line_no}");
            assert_eq!(
                indent % 4,
                0,
                "non-4-space indent on line {line_no}: {line:?}"
            );
        }
        for pair in non_empty.windows(2) {
            let (prev_no, prev_line, prev_indent) = pair[0];
            let (next_no, next_line, next_indent) = pair[1];
            if prev_line.trim_end().ends_with(':') {
                assert_eq!(
                    next_indent,
                    prev_indent + 4,
                    "expected +4 indent on line {next_no} after ':' on line {prev_no}: {next_line:?}"
                );
            }
        }
    }
}
