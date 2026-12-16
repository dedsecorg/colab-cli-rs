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
    connect_async,
    tungstenite::{client::IntoClientRequest, error::Error as WsError, http::HeaderValue, Message},
};
use url::Url;

const SSH_PATH: &str = "/colab/ssh";
const KEY_TYPES: &[&str] = &["id_ed25519.pub", "id_ecdsa.pub"];
const PUBKEY_HEADER: &str = "X-Colab-Ssh-Pubkey";
const SSH_HOST: &str = "root@colab-runtime";
const DEFAULT_REMOTE_DIR: &str = "/content";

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
            let pubkey = String::from_utf8_lossy(&res.stdout).trim().to_string();
            if pubkey.is_empty() {
                eprintln!(
                    "[colab] ssh-keygen produced no key for {}.",
                    priv_path.display()
                );
                Err(2)
            } else {
                Ok(pubkey)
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
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return Ok(trimmed.to_string());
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
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        return Ok(trimmed.to_string());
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
    let host = parsed.host_str().unwrap_or_default();
    let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!(
        "{scheme}://{host}{port_part}{SSH_PATH}\
       ?colab-runtime-proxy-token={}\
       &colab-client-agent={COLAB_CLIENT_AGENT}\
       &colab-client-agent=ssh-mode-{valid_mode}",
        session.token
    ))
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

pub async fn kill_stale_sshd(http: Client, session: &SessionState) {
    eprintln!("[colab] --force: killing stale SSH sessions...");
    let mut rt = ColabRuntime::new(
        http,
        &session.url,
        &session.token,
        session.kernel_id.clone(),
        session.session_id.clone(),
    );
    if let Err(e) = rt
        .execute_code(
            "import os; os.system('pkill -P $(pgrep -o -x sshd)')",
            false,
            Some(10.0),
            None,
            None,
        )
        .await
    {
        eprintln!("[colab] --force: failed to kill sshd: {e}");
    }
}

/// Runs the bidirectional WebSocket <-> stdin/stdout bridge for `ssh.exe -o ProxyCommand=...`
pub async fn run_proxy_bridge(ws_url: &str, pubkey: &str) -> i32 {
    let Ok(mut req) = ws_url.into_client_request() else {
        eprintln!("[colab] Invalid SSH WebSocket URL.");
        return 1;
    };
    // Colab rejects upgrades carrying an Origin header with HTTP 403.
    req.headers_mut().remove("Origin");
    if let Ok(pk_val) = HeaderValue::from_str(pubkey) {
        req.headers_mut().insert(PUBKEY_HEADER, pk_val);
    }
    req.headers_mut().insert(
        "X-Colab-Client-Agent",
        HeaderValue::from_static(COLAB_CLIENT_AGENT),
    );

    let mut ws_stream = match connect_async(req).await {
        Ok((stream, _)) => stream,
        Err(WsError::Http(resp)) => {
            let status = Some(resp.status().as_u16());
            let body = resp.body().as_deref().unwrap_or(&[]);
            let msg = explain_handshake_failure(status, body);
            eprintln!("[colab] {msg}");
            return 1;
        }
        Err(e) => {
            eprintln!(
                "[colab] WebSocket connection failed: {e}. Check your network and `colab status`."
            );
            return 1;
        }
    };

    let mut stdout = tokio::io::stdout();
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 16384];
        loop {
            match stdin.read(&mut buf).await {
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

    loop {
        tokio::select! {
            maybe_chunk = stdin_rx.recv() => {
                match maybe_chunk {
                    Some(chunk) => {
                        if ws_stream.send(Message::Binary(chunk)).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        let _ = ws_stream.close(None).await;
                        break;
                    }
                }
            }
            maybe_msg = ws_stream.next() => {
                match maybe_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if stdout.write_all(&data).await.is_err() || stdout.flush().await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if stdout.write_all(txt.as_bytes()).await.is_err()
                            || stdout.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if ws_stream.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
            _ = ping_tick.tick() => {
                if ws_stream.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
            }
        }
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
    if arg.is_empty() || arg.contains([' ', '\t', '"']) {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

pub fn build_proxy_command_line(
    session_name: &str,
    identity: Option<&str>,
    mode: &str,
    auth_provider: AuthProvider,
    config_path: Option<&Path>,
) -> Result<String> {
    let exe = std::env::current_exe()?;
    // Forward slashes work cleanly in both native Windows CreateProcessW and Git Bash MSYS sh
    let exe_str = exe.to_string_lossy().replace('\\', "/");

    let mut argv = vec![exe_str];
    if auth_provider != AuthProvider::Oauth2 {
        argv.push("--auth".to_string());
        argv.push(auth_provider.as_str().to_string());
    }
    if let Some(cfg) = config_path {
        let abs = fs::canonicalize(cfg).unwrap_or_else(|_| cfg.to_path_buf());
        argv.push("--config".to_string());
        argv.push(abs.to_string_lossy().replace('\\', "/"));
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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
    let _ = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), child.wait()).await;
    Ok(())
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
    cmd.args(&args);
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

pub fn spawn_remote_cmd_ssh(proxy_cmd: &str, identity: Option<&str>, cmd: &[String]) -> i32 {
    let mut args = build_ssh_base_args(proxy_cmd, identity);
    let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    args.push(if is_tty { "-t" } else { "-T" }.to_string());
    args.push(SSH_HOST.to_string());

    let joined = if cmd.len() == 1 {
        cmd[0].clone()
    } else {
        cmd.iter()
            .map(|w| {
                if w.contains([' ', '\'', '"', '$', '&', ';']) {
                    format!("'{}'", w.replace('\'', "'\\''"))
                } else {
                    w.clone()
                }
            })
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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
