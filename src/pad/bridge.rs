#![allow(unused_imports)]
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use fs2::FileExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::runtime::ColabRuntime;

pub fn build_remote_bridge_launch_cmd(port: u16, token: &str) -> String {
    let py_bridge = r#"import base64, hmac, http.server, json, os, signal, socketserver, subprocess, sys, time, urllib.request

PORT = int(sys.argv[1])
TOKEN = sys.argv[2]
MAX_BODY_BYTES = 64 * 1024 * 1024
TC_DIR = "/content/scratch/.toolchains"
WORK_DIR = "/content/scratch/work"
PID_FILE = TC_DIR + "/.bridge.pid"
TOK_FILE = TC_DIR + "/.bridge.token"
os.makedirs(TC_DIR, exist_ok=True)
os.makedirs(WORK_DIR, exist_ok=True)
try:
    os.setsid()
except OSError:
    pass

try:
    req = urllib.request.Request(
        f"http://127.0.0.1:{PORT}/health",
        headers={"X-Colab-Pad-Token": TOKEN},
    )
    with urllib.request.urlopen(req, timeout=0.4) as resp:
        if resp.status == 200:
            info = json.loads(resp.read().decode("utf-8"))
            if info.get("v") == 2:
                sys.exit(0)
except Exception:
    pass

if os.path.exists(PID_FILE):
    try:
        old_pid = int(open(PID_FILE).read().strip())
        if old_pid != os.getpid():
            os.kill(old_pid, signal.SIGTERM)
            for _ in range(10):
                time.sleep(0.05)
                os.kill(old_pid, 0)
            os.kill(old_pid, signal.SIGKILL)
    except Exception:
        pass

try:
    subprocess.run(["fuser", "-k", f"{PORT}/tcp"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
except Exception:
    pass

with open(TOK_FILE, "w") as tf:
    tf.write(TOKEN)
try:
    os.chmod(TOK_FILE, 0o600)
except Exception:
    pass

with open(PID_FILE, "w") as f:
    f.write(str(os.getpid()))

class ReusableTCPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    allow_reuse_address = True
    daemon_threads = True

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 60

    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status, obj):
        raw = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        if status >= 400:
            self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)

    def _check_auth(self):
        provided = self.headers.get("X-Colab-Pad-Token", "")
        if self.headers.get("Origin") or not hmac.compare_digest(provided, TOKEN):
            self._send_json(403, {"error": "forbidden"})
            return False
        return True

    def do_GET(self):
        if not self._check_auth():
            return
        if self.path == "/health":
            self._send_json(200, {"status": "ok", "v": 2, "ready": os.path.exists(TC_DIR + "/.ready")})
        else:
            self._send_json(404, {"error": "not_found"})

    def do_POST(self):
        if not self._check_auth():
            return
        if self.path != "/exec":
            self._send_json(404, {"error": "not_found"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        if length < 0 or length > MAX_BODY_BYTES:
            self._send_json(413, {"error": "payload_too_large"})
            return
        body = json.loads(self.rfile.read(length).decode("utf-8"))
        cmd = body.get("cmd", "")
        in_b64 = body.get("stdin_b64", "")
        timeout = float(body.get("timeout", 180))
        inp = base64.b64decode(in_b64) if in_b64 else None
        try:
            p = subprocess.Popen(
                ["/bin/bash", "-c", cmd],
                stdin=subprocess.PIPE if inp is not None else subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
            )
            try:
                out_b, err_b = p.communicate(input=inp, timeout=timeout)
                self._send_json(200, {
                    "code": p.returncode,
                    "stdout_b64": base64.b64encode(out_b).decode("ascii"),
                    "stderr_b64": base64.b64encode(err_b).decode("ascii"),
                })
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                out_b, err_b = p.communicate()
                err_b = (err_b or b"") + f"\nCommand timed out after {timeout}s".encode("utf-8")
                self._send_json(200, {
                    "code": 124,
                    "stdout_b64": base64.b64encode(out_b or b"").decode("ascii"),
                    "stderr_b64": base64.b64encode(err_b).decode("ascii"),
                })
        except Exception as e:
            self._send_json(500, {"error": str(e)})

ReusableTCPServer(("127.0.0.1", PORT), Handler).serve_forever()
"#;
    let mut py_bytes = py_bridge.as_bytes().to_vec();
    while !py_bytes.len().is_multiple_of(3) {
        py_bytes.push(b'\n');
    }
    let b64 = B64_STD.encode(&py_bytes);
    let safe_tok: String = token
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    format!(
        "mkdir -p /content/scratch/.toolchains /content/scratch/work; printf %s {b64} | base64 -d >/content/scratch/.toolchains/pad-bridge.py; setsid nohup python3 -u /content/scratch/.toolchains/pad-bridge.py {port} {safe_tok} </dev/null >/content/scratch/.toolchains/bridge.log 2>&1 & sleep 0.2"
    )
}
pub fn is_local_loopback_bridge_endpoint(endpoint: &str) -> bool {
    let Ok(parsed) = url::Url::parse(endpoint) else {
        return false;
    };
    parsed.scheme() == "http"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_some()
        && matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]" | "::1"))
}

pub async fn is_pad_bridge_healthy(http: &Client, endpoint: &str, token: &str) -> bool {
    if !is_local_loopback_bridge_endpoint(endpoint) {
        return false;
    }
    let url = format!("{}/health", endpoint.trim_end_matches('/'));
    let Ok(resp) = http
        .get(&url)
        .header("X-Colab-Pad-Token", token)
        .timeout(Duration::from_secs(3))
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    resp.json::<Value>()
        .await
        .ok()
        .and_then(|v| v.get("status").and_then(Value::as_str).map(|s| s == "ok"))
        .unwrap_or(false)
}

fn sanitize_bridge_session_stem(session_name: &str) -> String {
    session_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn bridge_state_file_path_in(dir: &Path, session_name: &str) -> PathBuf {
    let safe = sanitize_bridge_session_stem(session_name);
    dir.join(format!("pad-bridge-{safe}.json"))
}

pub(super) fn bridge_state_file_path(session_name: &str) -> Option<PathBuf> {
    crate::state::default_colab_dir()
        .ok()
        .map(|d| bridge_state_file_path_in(&d, session_name))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PadBridgeLocalState {
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_kernel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctl_rev: Option<String>,
}

struct BridgeLockGuard(File);

impl Drop for BridgeLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_bridge_file_lock(path: &Path, exclusive: bool) -> Option<BridgeLockGuard> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let mut file_opt = None;
    for delay_ms in [10u64, 25, 60, 0] {
        match OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(f) => {
                file_opt = Some(f);
                break;
            }
            Err(e) if delay_ms > 0 && crate::state::is_transient_windows_fs_error(&e) => {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            Err(_) => return None,
        }
    }
    let file = file_opt?;
    let locked = if exclusive {
        file.lock_exclusive()
    } else {
        file.lock_shared()
    };
    locked.ok()?;
    Some(BridgeLockGuard(file))
}

fn read_bridge_raw_text(path: &Path) -> Option<String> {
    for delay_ms in [10u64, 25, 60, 0] {
        match File::open(path) {
            Ok(mut f) => {
                let mut buf = String::new();
                match f.read_to_string(&mut buf) {
                    Ok(_) => return Some(crate::state::strip_utf8_bom(&buf).to_string()),
                    Err(e) if delay_ms > 0 && crate::state::is_transient_windows_fs_error(&e) => {
                        std::thread::sleep(Duration::from_millis(delay_ms));
                    }
                    Err(_) => return None,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) if delay_ms > 0 && crate::state::is_transient_windows_fs_error(&e) => {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            Err(_) => return None,
        }
    }
    None
}

pub fn read_pad_bridge_state_at(path: &Path) -> Option<PadBridgeLocalState> {
    if !path.exists() {
        return None;
    }
    let _guard = acquire_bridge_file_lock(path, false);
    let raw = read_bridge_raw_text(path)?;
    if raw.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<PadBridgeLocalState>(&raw).ok()
}

pub fn try_update_pad_bridge_state_at<F>(path: &Path, session_name: &str, f: F) -> Result<()>
where
    F: FnOnce(&mut PadBridgeLocalState),
{
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed creating state dir '{}'", parent.display()))?;
    }
    let _guard = acquire_bridge_file_lock(path, true)
        .ok_or_else(|| anyhow!("Failed acquiring exclusive lock for '{}'", path.display()))?;
    let mut state = read_bridge_raw_text(path)
        .filter(|s| !s.trim().is_empty())
        .and_then(|raw| serde_json::from_str::<PadBridgeLocalState>(&raw).ok())
        .unwrap_or_default();
    if state.session.is_empty() {
        state.session = session_name.to_string();
    }
    f(&mut state);

    let serialized =
        serde_json::to_vec_pretty(&state).context("Failed serializing pad bridge state")?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("Failed creating atomic temp file in '{}'", parent.display()))?;
    tmp.write_all(&serialized)
        .and_then(|()| tmp.flush())
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("Failed flushing atomic pad state for '{}'", path.display()))?;

    let mut cur_tmp = tmp;
    for delay_ms in [15u64, 35, 75, 140, 0] {
        match cur_tmp.persist(path) {
            Ok(_) => return Ok(()),
            Err(e) if delay_ms > 0 && crate::state::is_transient_windows_fs_error(&e.error) => {
                cur_tmp = e.file;
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            Err(e) => {
                return Err(anyhow::Error::from(e.error))
                    .with_context(|| format!("Failed atomically persisting '{}'", path.display()));
            }
        }
    }
    bail!("Exhausted atomic persist retries for '{}'", path.display())
}

pub fn update_pad_bridge_state_at<F>(path: &Path, session_name: &str, f: F)
where
    F: FnOnce(&mut PadBridgeLocalState),
{
    let _ = try_update_pad_bridge_state_at(path, session_name, f);
}

pub fn load_or_prepare_pad_bridge_state_at(
    path: &Path,
    session_name: &str,
    runtime_url: &str,
) -> PadBridgeLocalState {
    let norm_url = runtime_url.trim_end_matches('/');
    if let Some(st) = read_pad_bridge_state_at(path) {
        if norm_url.is_empty() || st.runtime_url.as_deref() == Some(norm_url) {
            return st;
        }
        let mut updated_out = st.clone();
        update_pad_bridge_state_at(path, session_name, |cur| {
            if cur.runtime_url.is_some() && cur.runtime_url.as_deref() != Some(norm_url) {
                cur.endpoint.clear();
                cur.pad_kernel_id = None;
                cur.pad_session_id = None;
                cur.ctl_rev = None;
            }
            cur.runtime_url = Some(norm_url.to_string());
            updated_out = cur.clone();
        });
        return updated_out;
    }
    PadBridgeLocalState {
        session: session_name.to_string(),
        runtime_url: (!norm_url.is_empty()).then(|| norm_url.to_string()),
        ..Default::default()
    }
}

pub fn load_persisted_pad_kernel_ids(
    session_name: &str,
    runtime_url: &str,
) -> Option<(String, Option<String>)> {
    let path = bridge_state_file_path(session_name)?;
    let st = read_pad_bridge_state_at(&path)?;
    let norm_url = runtime_url.trim_end_matches('/');
    if !norm_url.is_empty() && st.runtime_url.as_deref() != Some(norm_url) {
        return None;
    }
    st.pad_kernel_id.map(|kid| (kid, st.pad_session_id))
}

pub fn persist_pad_kernel_state_at(
    path: &Path,
    session_name: &str,
    runtime_url: &str,
    kernel_id: Option<&str>,
    session_id: Option<&str>,
    ctl_rev: Option<&str>,
) {
    let norm_url = runtime_url.trim_end_matches('/');
    update_pad_bridge_state_at(path, session_name, |st| {
        if !norm_url.is_empty() {
            if st.runtime_url.is_some() && st.runtime_url.as_deref() != Some(norm_url) {
                st.ctl_rev = None;
                st.endpoint.clear();
            }
            st.runtime_url = Some(norm_url.to_string());
        }
        st.pad_kernel_id = kernel_id.map(str::to_string);
        if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
            st.pad_session_id = Some(sid.to_string());
        }
        if let Some(rev) = ctl_rev {
            st.ctl_rev = Some(rev.to_string());
        } else if kernel_id.is_none() {
            st.ctl_rev = None;
        }
    });
}

pub fn load_or_generate_pad_bridge_token(session_name: &str) -> String {
    if let Some(path) = bridge_state_file_path(session_name) {
        if let Some(st) = read_pad_bridge_state_at(&path) {
            if st.token.len() >= 32 && st.token.chars().all(|c| c.is_ascii_alphanumeric()) {
                return st.token;
            }
        }
    }
    generate_pad_bridge_token()
}

pub fn save_local_pad_bridge_info_at(path: &Path, session_name: &str, endpoint: &str, token: &str) {
    if !endpoint.is_empty() && !is_local_loopback_bridge_endpoint(endpoint) {
        return;
    }
    update_pad_bridge_state_at(path, session_name, |st| {
        st.session = session_name.to_string();
        st.endpoint = endpoint.to_string();
        st.token = token.to_string();
    });
}

pub fn save_local_pad_bridge_info(session_name: &str, endpoint: &str, token: &str) {
    if let Some(path) = bridge_state_file_path(session_name) {
        save_local_pad_bridge_info_at(&path, session_name, endpoint, token);
    }
}

pub fn clear_local_pad_bridge_tunnel_endpoint_at(path: &Path, session_name: &str) {
    if !path.exists() {
        return;
    }
    let mut should_remove = false;
    update_pad_bridge_state_at(path, session_name, |st| {
        st.endpoint.clear();
        should_remove = st.token.is_empty() && st.pad_kernel_id.is_none() && st.ctl_rev.is_none();
    });
    if should_remove {
        let _guard = acquire_bridge_file_lock(path, true);
        let _ = fs::remove_file(path);
    }
}

pub fn clear_local_pad_bridge_tunnel_endpoint(session_name: &str) {
    if let Some(path) = bridge_state_file_path(session_name) {
        clear_local_pad_bridge_tunnel_endpoint_at(&path, session_name);
    }
}

pub fn clear_local_pad_bridge_info(session_name: &str) {
    invalidate_ctl_script_cache(session_name);
    if let Some(path) = bridge_state_file_path(session_name) {
        let _guard = acquire_bridge_file_lock(&path, true);
        let _ = fs::remove_file(&path);
    }
}

pub async fn try_connect_existing_bridge(
    http: &Client,
    session_name: &str,
) -> Option<PadTransport> {
    let path = bridge_state_file_path(session_name)?;
    let st = read_pad_bridge_state_at(&path)?;
    if st.endpoint.is_empty() || st.token.is_empty() {
        return None;
    }
    if is_local_loopback_bridge_endpoint(&st.endpoint)
        && is_pad_bridge_healthy(http, &st.endpoint, &st.token).await
    {
        return Some(PadTransport::Bridge {
            session_name: session_name.to_string(),
            http: http.clone(),
            endpoint: st.endpoint,
            token: st.token,
        });
    }
    clear_local_pad_bridge_tunnel_endpoint_at(&path, session_name);
    None
}

pub async fn probe_bridge_descriptor_with_runtime(
    http: &Client,
    session_name: &str,
    runtime_creds: Option<(&str, &str)>,
) -> Value {
    let Some(path) = bridge_state_file_path(session_name) else {
        return json!({ "present": false, "healthy": false });
    };
    let Some(st) = read_pad_bridge_state_at(&path) else {
        return json!({ "present": false, "healthy": false, "path": path.to_string_lossy() });
    };
    let url_matches = match (runtime_creds, st.runtime_url.as_deref()) {
        (Some((seed_url, seed_tok)), Some(saved_url)) => {
            let (live_url, _) = resolve_live_creds_for_session(session_name, seed_url, seed_tok);
            live_url.trim_end_matches('/') == saved_url
        }
        _ => true,
    };
    let pad_kid = if url_matches {
        st.pad_kernel_id.clone()
    } else {
        None
    };
    let ctl_rev = if url_matches {
        st.ctl_rev.clone()
    } else {
        None
    };

    if !st.token.is_empty() && !st.endpoint.is_empty() {
        if is_local_loopback_bridge_endpoint(&st.endpoint)
            && is_pad_bridge_healthy(http, &st.endpoint, &st.token).await
        {
            return json!({
                "present": true,
                "healthy": true,
                "mode": "local-tunnel",
                "endpoint": st.endpoint,
                "pad_kernel_id": pad_kid,
                "ctl_rev": ctl_rev,
                "path": path.to_string_lossy(),
            });
        }
        clear_local_pad_bridge_tunnel_endpoint_at(&path, session_name);
    }

    json!({
        "present": !st.endpoint.is_empty(),
        "healthy": false,
        "endpoint": "",
        "pad_kernel_id": pad_kid,
        "ctl_rev": ctl_rev,
        "path": path.to_string_lossy(),
    })
}

pub async fn probe_bridge_descriptor(http: &Client, session_name: &str) -> Value {
    probe_bridge_descriptor_with_runtime(http, session_name, None).await
}
