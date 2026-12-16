#![allow(dead_code)]

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::runtime::ColabRuntime;

pub const REMOTE_PAD_ROOT: &str = "/content/scratch";
pub const REMOTE_PAD_WORK: &str = "/content/scratch/work";
pub const REMOTE_PAD_TC: &str = "/content/scratch/.toolchains";
pub const REMOTE_PAD_LOCK: &str = "/content/scratch/.toolchains/.lock";
pub const REMOTE_PAD_READY: &str = "/content/scratch/.toolchains/.ready";
pub const REMOTE_PAD_SCRIPT: &str = "/content/scratch/.toolchains/pad-ctl.sh";
pub const REMOTE_PAD_LOG: &str = "/content/scratch/.toolchains/bootstrap.log";
pub const REMOTE_PAD_BRIDGE_PORT: u16 = 9932;

pub fn generate_pad_bridge_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

type LiveCredMap = std::collections::HashMap<String, (String, String)>;
static LIVE_CRED_BY_URL: std::sync::OnceLock<std::sync::Mutex<LiveCredMap>> =
    std::sync::OnceLock::new();

fn live_cred_store() -> &'static std::sync::Mutex<LiveCredMap> {
    LIVE_CRED_BY_URL.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub fn update_live_session_creds(
    session_name: &str,
    seed_url: &str,
    fresh_url: &str,
    fresh_token: &str,
) {
    if let Ok(mut map) = live_cred_store().lock() {
        let pair = (fresh_url.to_string(), fresh_token.to_string());
        map.insert(session_name.to_string(), pair.clone());
        map.insert(seed_url.to_string(), pair.clone());
        map.insert(fresh_url.to_string(), pair);
    }
}

pub fn resolve_live_creds_for_url(seed_url: &str, seed_token: &str) -> (String, String) {
    if let Ok(map) = live_cred_store().lock() {
        if let Some(found) = map.get(seed_url) {
            return found.clone();
        }
    }
    (seed_url.to_string(), seed_token.to_string())
}

pub fn is_runtime_keepalive_enabled() -> bool {
    match std::env::var("COLAB_KEEPALIVE") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

pub async fn touch_runtime_keepalive(session_name: &str, params: &KernelFallbackParams) -> bool {
    let (url_cl, tok_cl) = if let Ok(map) = live_cred_store().lock() {
        map.get(session_name)
            .or_else(|| map.get(&params.url))
            .cloned()
            .unwrap_or_else(|| (params.url.clone(), params.token.clone()))
    } else {
        (params.url.clone(), params.token.clone())
    };

    let api_sessions = format!("{}/api/sessions", url_cl.trim_end_matches('/'));
    let _ = params
        .http
        .get(&api_sessions)
        .header("X-Colab-Runtime-Proxy-Token", &tok_cl)
        .header("X-Colab-Client-Agent", crate::client::COLAB_CLIENT_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await;

    let http_cl = params.http.clone();
    let kid_cl = params.kernel_id.lock().ok().and_then(|g| g.clone());
    let sid_cl = params.session_id.clone();

    let res: Result<String> = async {
        let mut rt = ColabRuntime::new(
            http_cl.clone(),
            &url_cl,
            &tok_cl,
            kid_cl.clone(),
            sid_cl.clone(),
        );
        match rt.ensure_kernel().await {
            Ok(active_kid) => {
                if rt
                    .execute_code("pass", true, Some(15.0), None, None)
                    .await
                    .is_ok()
                {
                    return Ok(active_kid);
                }
            }
            Err(_) if kid_cl.is_some() => {}
            Err(e) => return Err(e),
        }
        let mut fresh_rt = ColabRuntime::new(http_cl, &url_cl, &tok_cl, None, sid_cl);
        let new_kid = fresh_rt.ensure_kernel().await?;
        let _ = fresh_rt
            .execute_code("pass", true, Some(15.0), None, None)
            .await?;
        Ok(new_kid)
    }
    .await;

    if let Ok(valid_kid) = res {
        if let Ok(mut guard) = params.kernel_id.lock() {
            *guard = Some(valid_kid);
        }
        true
    } else {
        false
    }
}
pub const LOCAL_PAD_DEFAULT_DIR: &str = ".colab/pad";

const PAD_TOOL_MAX_OUTPUT_BYTES: usize = 24 * 1024;
const PAD_SYNC_MAX_BYTES: u64 = 48 * 1024 * 1024;

const IGNORED_SYNC_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".colab",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".zig-cache",
    "zig-cache",
    ".next",
    ".nuxt",
    ".turbo",
    "CMakeFiles",
];

pub fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

pub fn validate_safe_rel_path(raw: &str) -> Result<String> {
    let norm = raw.trim().replace('\\', "/");
    if norm.is_empty() || norm == "." {
        return Ok(String::new());
    }
    if norm.starts_with('/') || norm.contains(':') || norm.chars().any(|c| c.is_control()) {
        bail!("Unsafe scratchpad relative path '{raw}': absolute or control paths are blocked.");
    }
    let mut clean_segs = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            bail!("Unsafe scratchpad path segment in '{raw}'.");
        }
        clean_segs.push(seg);
    }
    Ok(clean_segs.join("/"))
}

pub fn is_emoji_char(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x200D
            | 0x20E3
            | 0x203C
            | 0x2049
            | 0x231A..=0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23FA
            | 0x24C2
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0xFE0E..=0xFE0F
            | 0x1F000..=0x1F2FF
            | 0x1F300..=0x1FAFF
            | 0xE0020..=0xE007F
    )
}

#[derive(Debug, Clone)]
pub struct EmojiStreamFilter {
    last_emitted_space_or_bol: bool,
    just_stripped_emoji: bool,
}

impl Default for EmojiStreamFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl EmojiStreamFilter {
    pub fn new() -> Self {
        Self {
            last_emitted_space_or_bol: true,
            just_stripped_emoji: false,
        }
    }

    pub fn filter_chunk(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        for c in chunk.chars() {
            if is_emoji_char(c) {
                self.just_stripped_emoji = true;
                continue;
            }
            if self.just_stripped_emoji && self.last_emitted_space_or_bol && c == ' ' {
                self.just_stripped_emoji = false;
                continue;
            }
            self.just_stripped_emoji = false;
            self.last_emitted_space_or_bol = matches!(c, ' ' | '\t' | '\n' | '\r');
            out.push(c);
        }
        out
    }
}

pub fn strip_emojis(text: &str) -> String {
    let mut f = EmojiStreamFilter::new();
    f.filter_chunk(text)
}

pub fn filter_sse_chunk_emojis(
    v: &mut Value,
    think_filter: &mut EmojiStreamFilter,
    content_filter: &mut EmojiStreamFilter,
) {
    let Some(choices) = v.get_mut("choices").and_then(Value::as_array_mut) else {
        return;
    };
    for choice in choices {
        for container_key in ["delta", "message"] {
            let Some(obj) = choice.get_mut(container_key).and_then(Value::as_object_mut) else {
                continue;
            };
            for think_key in ["reasoning_content", "reasoning"] {
                if let Some(slot) = obj.get_mut(think_key) {
                    if let Some(raw) = slot.as_str() {
                        if !raw.is_empty() {
                            let clean = think_filter.filter_chunk(raw);
                            if clean.is_empty() {
                                *slot = Value::Null;
                            } else {
                                *slot = Value::String(clean);
                            }
                        }
                    }
                }
            }
            if let Some(slot) = obj.get_mut("content") {
                if let Some(raw) = slot.as_str() {
                    if !raw.is_empty() {
                        let clean = content_filter.filter_chunk(raw);
                        if clean.is_empty() {
                            *slot = Value::Null;
                        } else {
                            *slot = Value::String(clean);
                        }
                    }
                }
            }
        }
    }
}

pub const DEFAULT_PAD_EXEC_TIMEOUT_SECS: u64 = 180;
pub const DEFAULT_WIN_EXEC_TIMEOUT_SECS: u64 = 120;

pub fn clamp_tool_timeout_secs(raw: Option<u64>, default_secs: u64) -> u64 {
    raw.unwrap_or(default_secs).clamp(10, 1800)
}

pub fn is_known_chat_slash_cmd(word_lower: &str) -> bool {
    matches!(
        word_lower,
        "/pad"
            | "/win"
            | "/dev"
            | "/update"
            | "/emoji"
            | "/emojis"
            | "/hops"
            | "/web"
            | "/think"
            | "/ctx"
            | "/sources"
            | "/note"
            | "/pinned"
            | "/clear"
            | "/history"
            | "/transcript"
            | "/resume"
            | "/endpoint"
            | "/retry"
            | "/save"
            | "/copy"
            | "/paste"
            | "/attach"
            | "/system"
            | "/help"
            | "/?"
            | "/exit"
            | "/quit"
    )
}

fn line_known_slash_cmd(line: &str) -> Option<String> {
    let t = line.trim_start();
    if !t.starts_with('/') {
        return None;
    }
    let word = t
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if is_known_chat_slash_cmd(&word) {
        Some(word)
    } else {
        None
    }
}

fn is_inline_chainable_slash_segment(seg: &str) -> bool {
    let t = seg.trim();
    let Some(cmd) = line_known_slash_cmd(t) else {
        return false;
    };
    if matches!(cmd.as_str(), "/system" | "/note") {
        return false;
    }
    if matches!(cmd.as_str(), "/pad" | "/win") {
        let sub = t
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_ascii_lowercase();
        if sub == "run" {
            return false;
        }
    }
    true
}

fn split_inline_chained_segment(seg: &str, single_line: bool) -> Vec<String> {
    let chars: Vec<char> = seg.chars().collect();
    let n = chars.len();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    let mut paren_depth: usize = 0;

    while i < n {
        let ch = chars[i];
        if esc {
            esc = false;
            i += 1;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            esc = true;
            i += 1;
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '(' {
                paren_depth = paren_depth.saturating_add(1);
            } else if ch == ')' {
                paren_depth = paren_depth.saturating_sub(1);
            } else if paren_depth == 0 {
                // Explicit `;;` queue separator (ignored inside `for (;;)` by paren_depth == 0 + boundary check)
                if ch == ';'
                    && i + 1 < n
                    && chars[i + 1] == ';'
                    && !(i + 2 < n && chars[i + 2] == ';')
                {
                    let prev_ws = i == 0 || chars[i - 1].is_whitespace();
                    let next_ws = i + 2 >= n || chars[i + 2].is_whitespace();
                    let right_preview: String = chars[(i + 2)..].iter().collect();
                    if prev_ws || next_ws || line_known_slash_cmd(&right_preview).is_some() {
                        let piece: String = chars[start..i].iter().collect();
                        let clean = piece.trim();
                        if !clean.is_empty() {
                            parts.push(clean.to_string());
                        }
                        i += 2;
                        start = i;
                        continue;
                    }
                }
                if single_line {
                    let left_now: String = chars[start..i].iter().collect();
                    if is_inline_chainable_slash_segment(&left_now) {
                        if ch == ';' && !(i + 1 < n && chars[i + 1] == ';') {
                            let clean = left_now.trim();
                            if !clean.is_empty() {
                                parts.push(clean.to_string());
                            }
                            i += 1;
                            start = i;
                            continue;
                        }
                        if ch == '&' && i + 1 < n && chars[i + 1] == '&' {
                            let prev_ws = i > start && chars[i - 1].is_whitespace();
                            let next_ws = i + 2 < n && chars[i + 2].is_whitespace();
                            let right_preview: String = chars[(i + 2)..].iter().collect();
                            if (prev_ws && next_ws)
                                || line_known_slash_cmd(&right_preview).is_some()
                            {
                                let clean = left_now.trim();
                                if !clean.is_empty() {
                                    parts.push(clean.to_string());
                                }
                                i += 2;
                                start = i;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }

    let tail: String = chars[start..].iter().collect();
    let clean_tail = tail.trim();
    if !clean_tail.is_empty() {
        parts.push(clean_tail.to_string());
    }
    parts
}

pub fn expand_chat_command_batch(input: &str) -> Vec<String> {
    let norm = input.replace("\r\n", "\n");
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut raw_blocks: Vec<(String, bool)> = Vec::new();
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut cur_single_line_slash = false;
    let mut in_fence: Option<&'static str> = None;

    for line in trimmed.split('\n') {
        let lt = line.trim_start();
        let fence_marker = if lt.starts_with("```") {
            Some("```")
        } else if lt.starts_with("~~~") {
            Some("~~~")
        } else {
            None
        };

        if in_fence.is_none() {
            if lt.trim() == ";;" {
                if !cur_lines.is_empty() {
                    let joined = cur_lines.join("\n");
                    let single = cur_lines.len() == 1;
                    if !joined.trim().is_empty() {
                        raw_blocks.push((joined, single));
                    }
                    cur_lines.clear();
                }
                cur_single_line_slash = false;
                continue;
            }
            if let Some(cmd) = line_known_slash_cmd(lt) {
                if !cur_lines.is_empty() {
                    let joined = cur_lines.join("\n");
                    let single = cur_lines.len() == 1;
                    if !joined.trim().is_empty() {
                        raw_blocks.push((joined, single));
                    }
                    cur_lines.clear();
                }
                cur_lines.push(lt.trim_end());
                cur_single_line_slash = cmd != "/system";
                continue;
            }
            if cur_single_line_slash {
                let joined = cur_lines.join("\n");
                if !joined.trim().is_empty() {
                    raw_blocks.push((joined, true));
                }
                cur_lines.clear();
                cur_single_line_slash = false;
                if lt.trim().is_empty() {
                    continue;
                }
            }
        }

        if let Some(m) = fence_marker {
            match in_fence {
                None => in_fence = Some(m),
                Some(active) if active == m => in_fence = None,
                Some(_) => {}
            }
        }
        cur_lines.push(line);
    }

    if !cur_lines.is_empty() {
        let joined = cur_lines.join("\n");
        let single = cur_lines.len() == 1;
        if !joined.trim().is_empty() {
            raw_blocks.push((joined, single));
        }
    }

    let mut out = Vec::new();
    for (blk, is_single) in raw_blocks {
        if blk.contains("```") || blk.contains("~~~") {
            let clean = blk.trim();
            if !clean.is_empty() {
                out.push(clean.to_string());
            }
        } else {
            out.extend(split_inline_chained_segment(&blk, is_single));
        }
    }
    out
}

pub fn split_multiline_leading_slash_cmd(input: &str) -> Option<(String, String)> {
    let items = expand_chat_command_batch(input);
    if items.len() < 2 {
        return None;
    }
    let first = items[0].clone();
    if items.len() == 2 {
        return Some((first, items[1].clone()));
    }
    let mut rest = String::new();
    for (idx, item) in items[1..].iter().enumerate() {
        if idx > 0 {
            if line_known_slash_cmd(item).is_some() {
                rest.push('\n');
            } else {
                rest.push_str("\n;;\n");
            }
        }
        rest.push_str(item);
    }
    Some((first, rest))
}

fn is_safe_version_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && !s.starts_with('-')
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

fn is_safe_pkg_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s.contains("..")
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '@' | '/' | '.' | '-' | '_' | '+' | '=' | '~')
        })
}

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
    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status, obj):
        raw = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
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
            kw = {"capture_output": True, "timeout": timeout}
            if inp is not None:
                kw["input"] = inp
            else:
                kw["stdin"] = subprocess.DEVNULL
            p = subprocess.run(["/bin/bash", "-c", cmd], **kw)
            self._send_json(200, {
                "code": p.returncode,
                "stdout_b64": base64.b64encode(p.stdout).decode("ascii"),
                "stderr_b64": base64.b64encode(p.stderr).decode("ascii"),
            })
        except subprocess.TimeoutExpired as e:
            out_b = e.stdout if isinstance(e.stdout, bytes) else b""
            err_b = (e.stderr if isinstance(e.stderr, bytes) else b"") + f"\nCommand timed out after {timeout}s".encode("utf-8")
            self._send_json(200, {
                "code": 124,
                "stdout_b64": base64.b64encode(out_b).decode("ascii"),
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
        "mkdir -p /content/scratch/.toolchains /content/scratch/work; printf %s {b64} | base64 -d >/content/scratch/.toolchains/pad-bridge.py; nohup python3 -u /content/scratch/.toolchains/pad-bridge.py {port} {safe_tok} </dev/null >/content/scratch/.toolchains/bridge.log 2>&1 & sleep 0.2"
    )
}
pub async fn is_pad_bridge_healthy(http: &Client, endpoint: &str, token: &str) -> bool {
    let url = format!("{}/health", endpoint.trim_end_matches('/'));
    match http
        .get(&url)
        .header("X-Colab-Pad-Token", token)
        .timeout(Duration::from_secs(3))
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

fn bridge_state_file_path(session_name: &str) -> Option<PathBuf> {
    let safe: String = session_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    crate::state::default_colab_dir()
        .ok()
        .map(|d| d.join(format!("pad-bridge-{safe}.json")))
}

pub fn load_or_generate_pad_bridge_token(session_name: &str) -> String {
    if let Some(path) = bridge_state_file_path(session_name) {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(tok) = val
                    .get("token")
                    .and_then(Value::as_str)
                    .filter(|s| s.len() >= 32 && s.chars().all(|c| c.is_ascii_alphanumeric()))
                {
                    return tok.to_string();
                }
            }
        }
    }
    generate_pad_bridge_token()
}

pub fn save_local_pad_bridge_info(session_name: &str, endpoint: &str, token: &str) {
    if let Some(path) = bridge_state_file_path(session_name) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = json!({
            "session": session_name,
            "endpoint": endpoint,
            "token": token,
        });
        if let Ok(bytes) = serde_json::to_vec(&body) {
            let _ = fs::write(path, bytes);
        }
    }
}

pub fn clear_local_pad_bridge_info(session_name: &str) {
    if let Some(path) = bridge_state_file_path(session_name) {
        let _ = fs::remove_file(path);
    }
}

pub async fn try_connect_existing_bridge(
    http: &Client,
    session_name: &str,
) -> Option<PadTransport> {
    let path = bridge_state_file_path(session_name)?;
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let endpoint = val.get("endpoint")?.as_str()?.to_string();
    let token = val.get("token")?.as_str()?.to_string();
    if is_pad_bridge_healthy(http, &endpoint, &token).await {
        Some(PadTransport::Bridge {
            session_name: session_name.to_string(),
            http: http.clone(),
            endpoint,
            token,
        })
    } else {
        let _ = fs::remove_file(&path);
        None
    }
}

pub async fn probe_bridge_descriptor(http: &Client, session_name: &str) -> Value {
    let Some(path) = bridge_state_file_path(session_name) else {
        return json!({ "present": false, "healthy": false });
    };
    let Ok(raw) = fs::read_to_string(&path) else {
        return json!({ "present": false, "healthy": false, "path": path.to_string_lossy() });
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return json!({ "present": true, "healthy": false, "path": path.to_string_lossy() });
    };
    let endpoint = val.get("endpoint").and_then(Value::as_str).unwrap_or("");
    let token = val.get("token").and_then(Value::as_str).unwrap_or("");
    let healthy = !endpoint.is_empty() && is_pad_bridge_healthy(http, endpoint, token).await;
    json!({
        "present": true,
        "healthy": healthy,
        "endpoint": endpoint,
        "path": path.to_string_lossy(),
    })
}

#[derive(Debug, Clone)]
pub struct KernelFallbackParams {
    pub http: Client,
    pub url: String,
    pub token: String,
    pub kernel_id: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PadTransport {
    Bridge {
        session_name: String,
        http: Client,
        endpoint: String,
        token: String,
    },
    Ssh {
        session_name: String,
        proxy_cmd: String,
        identity: Option<String>,
        kernel_fallback: Option<KernelFallbackParams>,
    },
    Kernel {
        session_name: String,
        params: KernelFallbackParams,
    },
}

impl PadTransport {
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Bridge { .. } => "mux-bridge",
            Self::Ssh { .. } => "ssh",
            Self::Kernel { .. } => "kernel",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

async fn exec_via_kernel_params(
    params: &KernelFallbackParams,
    bash_cmd: &str,
    stdin_bytes: Option<&[u8]>,
    timeout_secs: u64,
) -> Result<ExecOutput> {
    let cmd_b64 = B64_STD.encode(bash_cmd.as_bytes());
    let in_b64 = B64_STD.encode(stdin_bytes.unwrap_or(&[]));
    let py = format!(
        "import base64, json, subprocess\n\
         _cmd = base64.b64decode('{cmd_b64}').decode('utf-8')\n\
         _inp = base64.b64decode('{in_b64}') if '{in_b64}' else None\n\
         try:\n\
             _p = subprocess.run(['/bin/bash', '-c', _cmd], input=_inp, capture_output=True, timeout={timeout_secs})\n\
             _code, _out_b, _err_b = _p.returncode, _p.stdout, _p.stderr\n\
         except subprocess.TimeoutExpired as _e:\n\
             _code = 124\n\
             _out_b = _e.stdout if isinstance(_e.stdout, bytes) else b''\n\
             _err_b = (_e.stderr if isinstance(_e.stderr, bytes) else b'') + b'\\nCommand timed out after {timeout_secs}s'\n\
         _res = json.dumps({{'code': _code, 'stdout': _out_b.decode('utf-8', 'replace'), 'stderr': _err_b.decode('utf-8', 'replace')}})\n\
         print('__COLAB_PAD_B64__:' + base64.b64encode(_res.encode('utf-8')).decode('ascii') + ':__END_PAD_B64__')\n"
    );
    let http_cl = params.http.clone();
    let (url_cl, tok_cl) = resolve_live_creds_for_url(&params.url, &params.token);
    let kid_cl = params.kernel_id.lock().ok().and_then(|g| g.clone());
    let sid_cl = params.session_id.clone();
    let t_budget = timeout_secs as f64 + 15.0;
    let mut rt = ColabRuntime::new(http_cl, &url_cl, &tok_cl, kid_cl, sid_cl);
    let used_kid = rt.ensure_kernel().await?;
    let msgs = rt
        .execute_code(&py, false, Some(t_budget), None, None)
        .await?;
    if let Ok(mut guard) = params.kernel_id.lock() {
        *guard = Some(used_kid);
    }

    let blob = serde_json::to_string(&msgs)?;
    let marker_start = "__COLAB_PAD_B64__:";
    let marker_end = ":__END_PAD_B64__";
    let Some(s_idx) = blob.find(marker_start) else {
        bail!("Scratchpad kernel execution did not return completion status.");
    };
    let after = &blob[s_idx + marker_start.len()..];
    let Some(e_idx) = after.find(marker_end) else {
        bail!("Scratchpad kernel output marker was truncated.");
    };
    let raw_json = B64_STD.decode(after[..e_idx].trim())?;
    let parsed: Value = serde_json::from_slice(&raw_json)?;
    Ok(ExecOutput {
        code: parsed.get("code").and_then(Value::as_i64).unwrap_or(1) as i32,
        stdout: parsed
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        stderr: parsed
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn is_ssh_slot_conflict(code: i32, stderr: &str) -> bool {
    code == 255
        && (stderr.contains("HTTP 429")
            || stderr.contains("Already-active SSH")
            || stderr.contains("another `colab ssh`"))
}

impl PadTransport {
    pub fn session_label(&self) -> &str {
        match self {
            Self::Bridge { session_name, .. }
            | Self::Ssh { session_name, .. }
            | Self::Kernel { session_name, .. } => session_name,
        }
    }

    pub async fn exec_bash_captured(
        &self,
        bash_cmd: &str,
        stdin_bytes: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<ExecOutput> {
        match self {
            Self::Bridge {
                http,
                endpoint,
                token,
                ..
            } => {
                let url = format!("{}/exec", endpoint.trim_end_matches('/'));
                let payload = json!({
                    "cmd": bash_cmd,
                    "stdin_b64": B64_STD.encode(stdin_bytes.unwrap_or(&[])),
                    "timeout": timeout_secs,
                });
                let resp = http
                    .post(&url)
                    .header("X-Colab-Pad-Token", token)
                    .timeout(Duration::from_secs(timeout_secs + 10))
                    .json(&payload)
                    .send()
                    .await
                    .context("Multiplexed scratchpad bridge request failed")?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let txt = resp.text().await.unwrap_or_default();
                    bail!("Scratchpad bridge HTTP {st}: {txt}");
                }
                let val: Value = resp.json().await?;
                let out_bytes = val
                    .get("stdout_b64")
                    .and_then(Value::as_str)
                    .and_then(|s| B64_STD.decode(s).ok())
                    .unwrap_or_default();
                let err_bytes = val
                    .get("stderr_b64")
                    .and_then(Value::as_str)
                    .and_then(|s| B64_STD.decode(s).ok())
                    .unwrap_or_default();
                Ok(ExecOutput {
                    code: val.get("code").and_then(Value::as_i64).unwrap_or(1) as i32,
                    stdout: String::from_utf8_lossy(&out_bytes).to_string(),
                    stderr: String::from_utf8_lossy(&err_bytes).to_string(),
                })
            }
            Self::Ssh {
                proxy_cmd,
                identity,
                kernel_fallback,
                ..
            } => {
                let mut cmd =
                    crate::ssh::make_ssh_tokio_command(proxy_cmd, identity.as_deref(), bash_cmd);
                if stdin_bytes.is_some() {
                    cmd.stdin(Stdio::piped());
                } else {
                    cmd.stdin(Stdio::null());
                }
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

                let mut child = cmd
                    .spawn()
                    .context("Failed launching OpenSSH client for scratchpad")?;
                let stdin_task = if let Some(input) = stdin_bytes {
                    child.stdin.take().map(|mut sin| {
                        let owned = input.to_vec();
                        tokio::spawn(async move {
                            let _ = sin.write_all(&owned).await;
                            let _ = sin.shutdown().await;
                        })
                    })
                } else {
                    None
                };
                let wait_res = tokio::time::timeout(
                    Duration::from_secs(timeout_secs),
                    child.wait_with_output(),
                )
                .await;
                if let Some(ref t) = stdin_task {
                    if wait_res.is_err() {
                        t.abort();
                    }
                }
                let out = wait_res
                    .map_err(|_| {
                        anyhow!("Remote scratchpad command timed out after {timeout_secs}s")
                    })?
                    .context("SSH scratchpad execution failed")?;
                if let Some(t) = stdin_task {
                    let _ = t.await;
                }

                let code = out.status.code().unwrap_or(1);
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();

                if is_ssh_slot_conflict(code, &stderr) {
                    if let Some(ref kp) = kernel_fallback {
                        return exec_via_kernel_params(kp, bash_cmd, stdin_bytes, timeout_secs)
                            .await;
                    }
                }
                Ok(ExecOutput {
                    code,
                    stdout,
                    stderr,
                })
            }
            Self::Kernel { params, .. } => {
                exec_via_kernel_params(params, bash_cmd, stdin_bytes, timeout_secs).await
            }
        }
    }

    pub async fn exec_bash_streaming(&self, bash_cmd: &str, timeout_secs: u64) -> Result<i32> {
        match self {
            Self::Ssh {
                proxy_cmd,
                identity,
                kernel_fallback,
                ..
            } => {
                let mut cmd =
                    crate::ssh::make_ssh_tokio_command(proxy_cmd, identity.as_deref(), bash_cmd);
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = cmd
                    .spawn()
                    .context("Failed launching OpenSSH client for scratchpad")?;

                let stdout_task = child.stdout.take().map(|out| {
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(out).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            println!("{line}");
                        }
                    })
                });
                let stderr_task = child.stderr.take().map(|err| {
                    tokio::spawn(async move {
                        let mut captured = Vec::new();
                        let mut lines = BufReader::new(err).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            captured.push(line);
                        }
                        captured.join("\n")
                    })
                });

                let status =
                    match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait())
                        .await
                    {
                        Ok(res) => res?,
                        Err(_) => {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            if let Some(t) = stdout_task {
                                t.abort();
                            }
                            if let Some(t) = stderr_task {
                                t.abort();
                            }
                            bail!("Remote scratchpad command timed out after {timeout_secs}s");
                        }
                    };

                if let Some(t) = stdout_task {
                    let _ = t.await;
                }
                let err_blob = match stderr_task {
                    Some(t) => t.await.unwrap_or_default(),
                    None => String::new(),
                };
                let code = status.code().unwrap_or(1);

                if is_ssh_slot_conflict(code, &err_blob) {
                    if let Some(ref kp) = kernel_fallback {
                        let res = exec_via_kernel_params(kp, bash_cmd, None, timeout_secs).await?;
                        if !res.stdout.is_empty() {
                            print!("{}", res.stdout);
                            if !res.stdout.ends_with('\n') {
                                println!();
                            }
                        }
                        if !res.stderr.is_empty() {
                            eprint!("{}", res.stderr);
                            if !res.stderr.ends_with('\n') {
                                eprintln!();
                            }
                        }
                        return Ok(res.code);
                    }
                }
                if !err_blob.is_empty() {
                    eprintln!("{err_blob}");
                }
                Ok(code)
            }
            Self::Bridge { .. } | Self::Kernel { .. } => {
                let res = self
                    .exec_bash_captured(bash_cmd, None, timeout_secs)
                    .await?;
                if !res.stdout.is_empty() {
                    print!("{}", res.stdout);
                    if !res.stdout.ends_with('\n') {
                        println!();
                    }
                }
                if !res.stderr.is_empty() {
                    eprint!("{}", res.stderr);
                    if !res.stderr.ends_with('\n') {
                        eprintln!();
                    }
                }
                Ok(res.code)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolchainKind {
    Rust,
    Zig,
    C,
    Node,
    Python,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainSpec {
    pub kind: ToolchainKind,
    pub version: String,
}

impl ToolchainSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let t = raw.trim();
        if t.is_empty() {
            bail!("Empty toolchain specification.");
        }
        let (name_raw, ver_opt) = match t.split_once('@') {
            Some((n, v)) => (n.trim(), Some(v.trim())),
            None => (t, None),
        };
        let (kind, default_ver) = match name_raw.to_ascii_lowercase().as_str() {
            "rust" | "rustc" | "cargo" => (ToolchainKind::Rust, "stable"),
            "zig" => (ToolchainKind::Zig, "latest"),
            "c" | "cc" | "cpp" | "c++" => (ToolchainKind::C, "zig"),
            "node" | "nodejs" | "npm" => (ToolchainKind::Node, "lts"),
            "python" | "py" | "uv" => (ToolchainKind::Python, "3.13"),
            other => bail!(
                "Unknown toolchain '{other}'. Supported: rust, zig, c, node, python (e.g. zig@latest, rust@1.85.0, rust@win, c@gcc, node@22, python@3.12)."
            ),
        };
        let ver = ver_opt.unwrap_or(default_ver);
        if !is_safe_version_token(ver) {
            bail!("Invalid toolchain version token '{ver}'.");
        }
        Ok(Self {
            kind,
            version: ver.to_string(),
        })
    }

    pub fn to_ctl_arg(&self) -> String {
        let k = match self.kind {
            ToolchainKind::Rust => "rust",
            ToolchainKind::Zig => "zig",
            ToolchainKind::C => "c",
            ToolchainKind::Node => "node",
            ToolchainKind::Python => "python",
        };
        format!("{k}@{}", self.version)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadPackageSpec {
    CargoAdd(String),
    CargoBinstall(String),
    NpmInstall(String),
    UvPipInstall(String),
    GitClone {
        repo: String,
        git_ref: Option<String>,
        dir: Option<String>,
    },
    ZigFetch(String),
}

impl PadPackageSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim().trim_start_matches('@');
        let Some((prefix_raw, rest_raw)) = trimmed.split_once(':') else {
            bail!(
                "Package spec '{raw}' needs an ecosystem prefix: crate:<name>, binstall:<bin>, npm:<pkg>, pypi:<pkg>, gh:<owner/repo>, or zig:<url>."
            );
        };
        let rest = rest_raw.trim();
        if rest.is_empty() {
            bail!("Missing package target after '{prefix_raw}:'.");
        }

        match prefix_raw.to_ascii_lowercase().as_str() {
            "crate" | "crates" | "cargo" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe crate specifier '{rest}'.");
                }
                Ok(Self::CargoAdd(rest.to_string()))
            }
            "binstall" | "bin" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe cargo-binstall specifier '{rest}'.");
                }
                Ok(Self::CargoBinstall(rest.to_string()))
            }
            "npm" | "node" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe npm package specifier '{rest}'.");
                }
                Ok(Self::NpmInstall(rest.to_string()))
            }
            "pypi" | "pip" | "uv" | "py" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe PyPI package specifier '{rest}'.");
                }
                Ok(Self::UvPipInstall(rest.replace('@', "==")))
            }
            "gh" | "github" => Self::parse_gh_clone(rest, None),
            "zig" => {
                let https_p = concat!("https", "://");
                let http_p = concat!("http", "://");
                if !(rest.starts_with(https_p) || rest.starts_with(http_p))
                    || rest.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"')
                {
                    bail!("Zig package spec expects a clean HTTP(S) tarball URL.");
                }
                Ok(Self::ZigFetch(rest.to_string()))
            }
            other => bail!(
                "Unsupported package prefix '{other}:'. Use crate:, binstall:, npm:, pypi:, gh:, or zig:."
            ),
        }
    }

    pub fn parse_gh_clone(raw_repo: &str, custom_dir: Option<&str>) -> Result<Self> {
        let clean = raw_repo
            .trim()
            .trim_start_matches('@')
            .strip_prefix("gh:")
            .unwrap_or(raw_repo.trim());

        let (owner_repo, git_ref) = match clean.split_once('@') {
            Some((lhs, rhs)) if !rhs.is_empty() => (lhs.trim(), Some(rhs.trim().to_string())),
            _ => (clean, None),
        };
        let (owner, repo_raw) = owner_repo
            .split_once('/')
            .ok_or_else(|| anyhow!("Expected GitHub repo 'owner/repo[@ref]', got '{raw_repo}'."))?;
        let repo = repo_raw.trim_end_matches(".git");
        if !is_safe_version_token(owner) || !is_safe_version_token(repo) || repo.contains('/') {
            bail!("Invalid GitHub owner/repo in '{raw_repo}'.");
        }
        if let Some(ref r) = git_ref {
            if !is_safe_version_token(r) {
                bail!("Invalid Git ref '{r}'.");
            }
        }
        let dir = match custom_dir {
            Some(d) => {
                let safe = validate_safe_rel_path(d)?;
                if safe.is_empty() {
                    None
                } else {
                    Some(safe)
                }
            }
            None => None,
        };
        Ok(Self::GitClone {
            repo: format!("{owner}/{repo}"),
            git_ref,
            dir,
        })
    }

    pub fn to_shell_snippet(&self) -> String {
        match self {
            Self::CargoAdd(spec) => {
                let q = shell_single_quote(spec);
                format!(
                    "if [ ! -f Cargo.toml ]; then cargo init --bin --name pad_app .; fi && cargo add -- {q}"
                )
            }
            Self::CargoBinstall(spec) => {
                let q = shell_single_quote(spec);
                format!("cargo-binstall -y --no-symlinks -- {q}")
            }
            Self::NpmInstall(spec) => {
                let q = shell_single_quote(spec);
                format!(
                    "if [ ! -f package.json ]; then npm init -y >/dev/null; fi && npm install -- {q}"
                )
            }
            Self::UvPipInstall(spec) => {
                let q = shell_single_quote(spec);
                format!(
                    "if [ ! -d .venv ]; then uv venv .venv; fi && uv pip install --python .venv/bin/python -- {q}"
                )
            }
            Self::GitClone { repo, git_ref, dir } => {
                let gh_url = format!(
                    "{}/{repo}.git",
                    concat!("https", "://", "github", ".", "com")
                );
                let target_dir = dir
                    .clone()
                    .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or("repo").to_string());
                let q_url = shell_single_quote(&gh_url);
                let q_dir = shell_single_quote(&target_dir);
                match git_ref {
                    Some(r) => {
                        let q_ref = shell_single_quote(r);
                        format!(
                            "rm -rf -- {q_dir} && git clone --depth 1 --branch {q_ref} -- {q_url} {q_dir}"
                        )
                    }
                    None => format!("rm -rf -- {q_dir} && git clone --depth 1 -- {q_url} {q_dir}"),
                }
            }
            Self::ZigFetch(url) => {
                let q = shell_single_quote(url);
                format!("zig fetch --save {q}")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadTemplate {
    Rust,
    Zig,
    C,
    Cuda,
    Node,
    Python,
}

impl PadTemplate {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" | "cargo" => Ok(Self::Rust),
            "zig" => Ok(Self::Zig),
            "c" | "cc" => Ok(Self::C),
            "cuda" | "cu" | "nvcc" => Ok(Self::Cuda),
            "node" | "js" | "ts" | "npm" => Ok(Self::Node),
            "python" | "py" | "uv" => Ok(Self::Python),
            other => bail!(
                "Unknown template '{other}'. Supported templates: rust, zig, c, cuda, node, python."
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadReplCommand {
    Status,
    Help,
    Auto {
        enable: Option<bool>,
        save: bool,
    },
    Win {
        enable: Option<bool>,
        save: bool,
    },
    Use(Vec<ToolchainSpec>),
    Add(Vec<PadPackageSpec>),
    Clone {
        spec: PadPackageSpec,
    },
    Init {
        template: PadTemplate,
        name: Option<String>,
    },
    Run {
        command: String,
        windows_target: bool,
        auto_pull: bool,
    },
    Push {
        local: Option<String>,
        remote: Option<String>,
    },
    Pull {
        remote: Option<String>,
        local: Option<String>,
    },
    Ls {
        subpath: Option<String>,
    },
    Clean,
}

impl PadReplCommand {
    pub fn parse(line: &str) -> Option<Result<Self>> {
        let trimmed = line.trim();
        let rest = if trimmed == "/pad" {
            ""
        } else {
            trimmed
                .strip_prefix("/pad ")
                .or_else(|| trimmed.strip_prefix("/pad\t"))?
                .trim()
        };

        if rest.is_empty() || rest.eq_ignore_ascii_case("status") {
            return Some(Ok(Self::Status));
        }
        if rest.eq_ignore_ascii_case("help") || rest == "?" {
            return Some(Ok(Self::Help));
        }
        if rest.eq_ignore_ascii_case("clean") {
            return Some(Ok(Self::Clean));
        }

        let (sub, tail_raw) = match rest.split_once(char::is_whitespace) {
            Some((s, t)) => (s, t.trim()),
            None => (rest, ""),
        };

        Some(match sub.to_ascii_lowercase().as_str() {
            "auto" => {
                let mut save = false;
                let mut enable: Option<bool> = None;
                for tok in tail_raw.split_whitespace() {
                    match tok.to_ascii_lowercase().as_str() {
                        "--save" => save = true,
                        "on" | "true" | "1" => enable = Some(true),
                        "off" | "false" | "0" => enable = Some(false),
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /pad auto [on|off] [--save] (unexpected '{other}')"
                            )))
                        }
                    }
                }
                Ok(Self::Auto { enable, save })
            }
            "win" => {
                let mut save = false;
                let mut enable: Option<bool> = None;
                for tok in tail_raw.split_whitespace() {
                    match tok.to_ascii_lowercase().as_str() {
                        "--save" => save = true,
                        "on" | "true" | "1" => enable = Some(true),
                        "off" | "false" | "0" => enable = Some(false),
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /pad win [on|off] [--save] (unexpected '{other}')"
                            )))
                        }
                    }
                }
                Ok(Self::Win { enable, save })
            }
            "use" => {
                if tail_raw.is_empty() {
                    Err(anyhow!(
                        "Usage: /pad use <rust[@ver|win]|zig[@ver]|c[@zig|gcc]|node[@ver]|python[@ver]>..."
                    ))
                } else {
                    tail_raw
                        .split_whitespace()
                        .map(ToolchainSpec::parse)
                        .collect::<Result<Vec<_>>>()
                        .map(Self::Use)
                }
            }
            "add" => {
                if tail_raw.is_empty() {
                    Err(anyhow!(
                        "Usage: /pad add <crate:name|binstall:bin|npm:pkg|pypi:pkg|gh:owner/repo>..."
                    ))
                } else {
                    tail_raw
                        .split_whitespace()
                        .map(PadPackageSpec::parse)
                        .collect::<Result<Vec<_>>>()
                        .map(Self::Add)
                }
            }
            "clone" => {
                let mut parts = tail_raw.split_whitespace();
                let Some(repo) = parts.next() else {
                    return Some(Err(anyhow!("Usage: /pad clone <owner/repo[@ref]> [dir]")));
                };
                let dir = parts.next();
                PadPackageSpec::parse_gh_clone(repo, dir).map(|spec| Self::Clone { spec })
            }
            "init" => {
                let mut parts = tail_raw.split_whitespace();
                let Some(lang) = parts.next() else {
                    return Some(Err(anyhow!(
                        "Usage: /pad init <rust|zig|c|cuda|node|python> [dir]"
                    )));
                };
                let name_res = match parts.next() {
                    Some(n) => validate_safe_rel_path(n)
                        .map(|s| if s.is_empty() { None } else { Some(s) }),
                    None => Ok(None),
                };
                match (PadTemplate::parse(lang), name_res) {
                    (Ok(template), Ok(name)) => Ok(Self::Init { template, name }),
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            }
            "run" | "exec" => {
                let mut win = false;
                let mut pull = false;
                let mut rem = tail_raw;
                loop {
                    if let Some(after) = rem.strip_prefix("--win ") {
                        win = true;
                        rem = after.trim_start();
                    } else if let Some(after) = rem.strip_prefix("--pull ") {
                        pull = true;
                        rem = after.trim_start();
                    } else {
                        break;
                    }
                }
                if rem.is_empty() {
                    Err(anyhow!("Usage: /pad run [--win] [--pull] <command>"))
                } else {
                    Ok(Self::Run {
                        command: rem.to_string(),
                        windows_target: win,
                        auto_pull: pull,
                    })
                }
            }
            "push" => {
                let mut parts = tail_raw.split_whitespace();
                let local = parts.next().map(str::to_string);
                let remote = match parts.next() {
                    Some(r) => match validate_safe_rel_path(r) {
                        Ok(s) if !s.is_empty() => Some(s),
                        Ok(_) => None,
                        Err(e) => return Some(Err(e)),
                    },
                    None => None,
                };
                Ok(Self::Push { local, remote })
            }
            "pull" => {
                let mut parts = tail_raw.split_whitespace();
                let remote = match parts.next() {
                    Some(r) if r != "." => match validate_safe_rel_path(r) {
                        Ok(s) if !s.is_empty() => Some(s),
                        Ok(_) => None,
                        Err(e) => return Some(Err(e)),
                    },
                    _ => None,
                };
                let local = parts.next().map(str::to_string);
                Ok(Self::Pull { remote, local })
            }
            "ls" | "files" => {
                let subpath = if tail_raw.is_empty() {
                    None
                } else {
                    match validate_safe_rel_path(tail_raw) {
                        Ok(s) if !s.is_empty() => Some(s),
                        Ok(_) => None,
                        Err(e) => return Some(Err(e)),
                    }
                };
                Ok(Self::Ls { subpath })
            }
            other => Err(anyhow!(
                "Unknown /pad subcommand '{other}'. Try `/pad help` (status, use, add, clone, init, run, push, pull, ls, clean, auto)."
            )),
        })
    }
}

pub fn format_pad_help() -> &'static str {
    "[colab] Remote Colab Scratchpad (/content/scratch/work <-> .colab/pad):\n\
     \x20 /pad [status]                      Show warm toolchain versions, CPU/disk, and workspace files\n\
     \x20 /pad use <lang[@ver]>...           Switch/install prebuilt rust (@stable|@nightly|@1.85.0|@win), zig, c (@zig|@gcc), node, python\n\
     \x20 /pad add <prefix:pkg>...           Install crate:, binstall:, npm:, pypi:, gh:, or zig: packages\n\
     \x20 /pad clone <owner/repo[@ref]>      Shallow git clone (--depth 1) into remote scratchpad\n\
     \x20 /pad init <rust|zig|c|cuda|node|py> Scaffold a project template in /content/scratch/work\n\
     \x20 /pad run [--win] [--pull] <cmd>    Run throttled build/test on Colab (--win sets Windows target; --pull syncs on exit 0)\n\
     \x20 /pad push [local] [remote_sub]     Push clean local files (skipping target/, node_modules/, .venv/)\n\
     \x20 /pad pull [remote_sub] [local_dir] Pull clean sources & release binaries to .colab/pad/\n\
     \x20 /pad ls [subpath] | /pad clean     List or wipe /content/scratch/work (keeps .toolchains warm)\n\
     \x20 /pad auto [on|off] [--save]        Let the LLM write, compile, and verify code in /content/scratch/work\n     \x20 /pad win [on|off] [--save]         Let the LLM pull & execute .exe commands natively on Windows in .colab/pad"
}

pub fn generate_remote_pad_ctl_script() -> String {
    let zig_idx = concat!(
        "https",
        "://",
        "ziglang",
        ".",
        "org",
        "/download/index.json"
    );
    let zig_mirror = concat!(
        "https",
        "://",
        "pkg",
        ".",
        "hexops",
        ".",
        "org",
        "/zig/index.json"
    );
    let rustup_url = concat!("https", "://", "sh", ".", "rustup", ".", "rs");
    let binstall_url = concat!(
        "https",
        "://",
        "github",
        ".",
        "com",
        "/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-x86_64-unknown-linux-musl.tgz"
    );
    let node_dist = concat!("https", "://", "nodejs", ".", "org", "/dist");
    let uv_install = concat!("https", "://", "astral", ".", "sh", "/uv/install.sh");

    let tpl = r#"#!/usr/bin/env bash
# pad-ctl-v8
set -euo pipefail

PAD_ROOT="/content/scratch"
PAD_WORK="/content/scratch/work"
PAD_TC="/content/scratch/.toolchains"
PAD_BIN="$PAD_TC/bin"
mkdir -p "$PAD_WORK" "$PAD_BIN" "$PAD_TC/uv-cache" "$PAD_TC/uv-python"

cat > "$PAD_TC/env.sh" <<'ENVEOF'
export COLAB_PAD_ROOT="/content/scratch"
export COLAB_PAD_WORK="/content/scratch/work"
export COLAB_PAD_TC="/content/scratch/.toolchains"
export RUSTUP_HOME="/content/scratch/.toolchains/rustup"
export CARGO_HOME="/content/scratch/.toolchains/cargo"
export UV_CACHE_DIR="/content/scratch/.toolchains/uv-cache"
export UV_PYTHON_INSTALL_DIR="/content/scratch/.toolchains/uv-python"
export PATH="/content/scratch/.toolchains/bin:/content/scratch/.toolchains/cargo/bin:/content/scratch/.toolchains/node-current/bin:$HOME/.local/bin:$PATH"
if [ -f "/content/scratch/.toolchains/c-env.sh" ]; then
  . "/content/scratch/.toolchains/c-env.sh"
fi
ENVEOF

. "$PAD_TC/env.sh"

install_zig() {
  local req="${1:-latest}"
  local meta
  meta="$(python3 - "$req" "__ZIG_IDX__" "__ZIG_MIRROR__" <<'PYEOF'
import json, sys, urllib.request

req, primary, mirror = sys.argv[1], sys.argv[2], sys.argv[3]

def load_json(u):
    r = urllib.request.Request(u, headers={"User-Agent": "colab-cli-pad"})
    with urllib.request.urlopen(r, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))

data = load_json(primary)
key = None
if req in ("latest", "stable"):
    versions = [k for k in data.keys() if k != "master" and k[0].isdigit()]
    versions.sort(key=lambda s: [int(x) if x.isdigit() else x for x in s.replace("-", ".").split(".")], reverse=True)
    key = versions[0] if versions else "master"
elif req in data:
    key = req
else:
    mdata = load_json(mirror)
    if req in mdata:
        data = mdata
        key = req
    else:
        matches = [k for k in mdata.keys() if k.startswith(req)]
        if matches:
            data = mdata
            key = sorted(matches)[-1]

if not key or key not in data:
    sys.exit(f"Zig version '{req}' not found")
entry = data[key].get("x86_64-linux") or data[key].get("linux-x86_64")
if not entry or "tarball" not in entry:
    sys.exit(f"No x86_64-linux prebuilt tarball for Zig '{key}'")
print(f"{key}|{entry['tarball']}")
PYEOF
)"
  local ver="${meta%%|*}"
  local url="${meta#*|}"
  local dest="$PAD_TC/zig-$ver"
  if [ ! -x "$dest/zig" ]; then
    local tmp
    tmp="$(mktemp -d "$PAD_TC/.tmp-zig.XXXXXX")"
    curl -fsSL "$url" | tar -xJ -C "$tmp" --strip-components=1
    rm -rf "$dest"
    mv "$tmp" "$dest"
  fi
  ln -sfn "$dest" "$PAD_TC/zig-current"
  ln -sfn "$PAD_TC/zig-current/zig" "$PAD_BIN/zig"
  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig cc "$@"\n' > "$PAD_BIN/zig-cc"
  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig c++ "$@"\n' > "$PAD_BIN/zig-c++"
  chmod +x "$PAD_BIN/zig-cc" "$PAD_BIN/zig-c++"
  ensure_win_shims
}

ensure_win_shims() {
  if [ ! -x "$PAD_BIN/zig" ]; then
    return 0
  fi
  if [ ! -f "$PAD_TC/winlib/.v7" ] || [ ! -s "$PAD_TC/winlib/libsynchronization.a" ]; then
    rm -rf "$PAD_TC/winlib"
    mkdir -p "$PAD_TC/winlib"
    cat > "$PAD_TC/winlib/synchronization.def" <<'DEFEOF'
LIBRARY api-ms-win-core-synch-l1-2-0.dll
EXPORTS
WaitOnAddress
WakeByAddressAll
WakeByAddressSingle
DEFEOF
    "$PAD_BIN/zig" dlltool -m i386:x86-64 -d "$PAD_TC/winlib/synchronization.def" -l "$PAD_TC/winlib/libsynchronization.a" >/dev/null 2>&1 || true
    cp -f "$PAD_TC/winlib/libsynchronization.a" "$PAD_TC/winlib/libsynchronization.dll.a" 2>/dev/null || true
    touch "$PAD_TC/winlib/.v7"
  fi

  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig ar "$@"\n' > "$PAD_BIN/zig-ar"
  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig ranlib "$@"\n' > "$PAD_BIN/zig-ranlib"
  chmod +x "$PAD_BIN/zig-ar" "$PAD_BIN/zig-ranlib"

  cat > "$PAD_BIN/x86_64-w64-mingw32-dlltool" <<'DLLEOF'
#!/usr/bin/env bash
args=()
while [ $# -gt 0 ]; do
  case "$1" in
    -f|--temp-prefix) shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
exec /content/scratch/.toolchains/bin/zig dlltool "${args[@]}"
DLLEOF
  chmod +x "$PAD_BIN/x86_64-w64-mingw32-dlltool"

  cat > "$PAD_BIN/zig-cc-win" <<'ZCWEOF'
#!/usr/bin/env python3
import os, shlex, sys

def expand_args(argv):
    out = []
    for a in argv:
        if a.startswith("@") and os.path.isfile(a[1:]):
            raw = open(a[1:], "r", encoding="utf-8", errors="replace").read()
            out.extend(shlex.split(raw))
        else:
            out.append(a)
    return out

prog = os.path.basename(sys.argv[0]).lower()
is_cxx = ("cxx" in prog) or ("g++" in prog) or ("c++" in prog) or (os.environ.get("ZIG_WIN_MODE") == "c++")
raw_args = expand_args(sys.argv[1:])

is_no_link = any(
    a in ("-c", "-S", "-E", "-M", "-MM", "-v", "--version", "-V", "-dumpmachine", "-dumpversion")
    for a in raw_args
)
has_crt2 = any(a.endswith(("crt2.o", "dllcrt2.o")) for a in raw_args)

user_lib_dirs = ["/content/scratch/.toolchains/winlib"]
idx = 0
while idx < len(raw_args):
    cur = raw_args[idx]
    d = None
    if cur == "-L" and idx + 1 < len(raw_args):
        d = raw_args[idx + 1]
        idx += 2
    elif cur.startswith("-L") and len(cur) > 2:
        d = cur[2:]
        idx += 1
    else:
        idx += 1
    if d and os.path.isdir(d) and ("/rustlib/" not in d) and (not d.startswith("/usr")):
        if d not in user_lib_dirs:
            user_lib_dirs.append(d)

def archive_needs_cxx(path):
    try:
        blob = open(path, "rb").read(4 * 1024 * 1024)
        return any(sym in blob for sym in (b"_Znw", b"_Zdl", b"_ZNSt", b"__cxa_", b"__gxx_personality"))
    except Exception:
        return False

def resolve_user_archive(spec, prefer_static):
    if spec in ("synchronization", ":libsynchronization.a"):
        p = "/content/scratch/.toolchains/winlib/libsynchronization.a"
        return p if os.path.isfile(p) else None
    if spec.startswith(":"):
        fname = spec[1:]
        for d in user_lib_dirs:
            p = os.path.join(d, fname)
            if os.path.isfile(p):
                return p
        return None
    if not prefer_static:
        for d in user_lib_dirs:
            for cand in (f"lib{spec}.dll.a", f"{spec}.dll.a"):
                p = os.path.join(d, cand)
                if os.path.isfile(p):
                    return p
            for cand in (f"{spec}.dll", f"lib{spec}.dll"):
                if os.path.isfile(os.path.join(d, cand)):
                    return None
    for d in user_lib_dirs:
        for cand in (f"lib{spec}.a", f"{spec}.a", f"{spec}.lib"):
            p = os.path.join(d, cand)
            if os.path.isfile(p):
                return p
    return None

drop_exact = {
    "-fno-use-linker-plugin",
    "-nodefaultlibs",
    "-Wl,--disable-auto-image-base",
    "-Wl,--enable-auto-image-base",
    "-Wl,--enable-runtime-pseudo-reloc",
    "-Wl,--large-address-aware",
    "-Wl,-O1",
}
drop_libs = {"gcc", "msvcrt", "mingwex", "mingw32", ":libpthread.a"}
cxx_libs = {"stdc++", "c++", "c++abi"}

zig_win_target = (
    "aarch64-windows-gnu"
    if prog.startswith("aarch64-w64-mingw32-")
    else os.environ.get("COLAB_PAD_ZIG_WIN_TARGET", "x86_64-windows-gnu")
)
cmd = [
    "/content/scratch/.toolchains/bin/zig",
    "cc",
    "-target",
    zig_win_target,
]
if not is_no_link:
    cmd.append("-L/content/scratch/.toolchains/winlib")
    if has_crt2:
        cmd.append("-nostartfiles")

bstatic = False
skip_next = False
for i, a in enumerate(raw_args):
    if skip_next:
        skip_next = False
        continue
    if a in drop_exact or a.startswith("--target="):
        continue
    if a == "-target" and i + 1 < len(raw_args):
        skip_next = True
        continue
    if a in ("-static", "-Wl,-Bstatic", "-Wl,-dn", "-Wl,-non_shared"):
        bstatic = True
    elif a in ("-Wl,-Bdynamic", "-Wl,-dy", "-Wl,-call_shared"):
        bstatic = False

    lib_spec = None
    if a == "-l" and i + 1 < len(raw_args):
        lib_spec = raw_args[i + 1]
        skip_next = True
    elif a.startswith("-l") and len(a) > 2:
        lib_spec = a[2:]

    if lib_spec is not None:
        if lib_spec in cxx_libs:
            is_cxx = True
            continue
        if is_no_link or lib_spec in drop_libs:
            continue
        if lib_spec == "gcc_eh":
            cmd.append("-lunwind")
            continue
        resolved = resolve_user_archive(lib_spec, bstatic)
        if resolved:
            if not is_cxx and archive_needs_cxx(resolved):
                is_cxx = True
            cmd.append(resolved)
        else:
            cmd.append(f"-l{lib_spec}")
        continue

    if is_no_link:
        if a == "-L" and i + 1 < len(raw_args):
            skip_next = True
            continue
        if a.startswith(("-Wl,", "-L")):
            continue
    else:
        if not is_cxx and a.endswith((".a", ".o", ".obj")) and os.path.isfile(a):
            if archive_needs_cxx(a):
                is_cxx = True

    if a.startswith("-Wl,") and a.endswith(".def") and "," not in a[4:]:
        if not is_no_link:
            cmd.append(a[4:])
        continue
    cmd.append(a)

if is_cxx:
    cmd[1] = "c++"

os.execv(cmd[0], cmd)
ZCWEOF
  chmod +x "$PAD_BIN/zig-cc-win"

  printf '#!/usr/bin/env bash\nZIG_WIN_MODE=c++ exec /content/scratch/.toolchains/bin/zig-cc-win "$@"\n' > "$PAD_BIN/zig-cxx-win"
  ln -sf "$PAD_BIN/zig-cc-win" "$PAD_BIN/x86_64-w64-mingw32-gcc"
  ln -sf "$PAD_BIN/zig-cxx-win" "$PAD_BIN/x86_64-w64-mingw32-g++"
  ln -sf "$PAD_BIN/zig-ar" "$PAD_BIN/x86_64-w64-mingw32-ar"
  ln -sf "$PAD_BIN/zig-ranlib" "$PAD_BIN/x86_64-w64-mingw32-ranlib"
  ln -sf "$PAD_BIN/zig-cc-win" "$PAD_BIN/aarch64-w64-mingw32-gcc"
  ln -sf "$PAD_BIN/zig-cxx-win" "$PAD_BIN/aarch64-w64-mingw32-g++"
  ln -sf "$PAD_BIN/zig-ar" "$PAD_BIN/aarch64-w64-mingw32-ar"
  ln -sf "$PAD_BIN/zig-ranlib" "$PAD_BIN/aarch64-w64-mingw32-ranlib"
  chmod +x "$PAD_BIN/zig-cxx-win"
}

install_rust() {
  local req="${1:-stable}"
  local tc="$req"
  local add_win=0
  if [ "$req" = "win" ] || [ "$req" = "windows" ]; then
    tc="stable"
    add_win=1
  fi
  if [ ! -x "$CARGO_HOME/bin/rustup" ]; then
    curl -fsSL "__RUSTUP_URL__" | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "$tc"
  else
    "$CARGO_HOME/bin/rustup" toolchain install "$tc" --profile minimal
    "$CARGO_HOME/bin/rustup" default "$tc"
  fi
  if [ "$add_win" -eq 1 ]; then
    "$CARGO_HOME/bin/rustup" target add x86_64-pc-windows-gnu
    "$CARGO_HOME/bin/rustup" target add aarch64-pc-windows-gnullvm >/dev/null 2>&1 || true
  fi
  if [ ! -x "$CARGO_HOME/bin/cargo-binstall" ]; then
    local tmp
    tmp="$(mktemp -d "$PAD_TC/.tmp-binstall.XXXXXX")"
    if curl -fsSL "__BINSTALL_URL__" | tar -xz -C "$tmp" 2>/dev/null; then
      mv "$tmp/cargo-binstall" "$CARGO_HOME/bin/cargo-binstall"
      chmod +x "$CARGO_HOME/bin/cargo-binstall"
    fi
    rm -rf "$tmp"
  fi
}

install_node() {
  local req="${1:-lts}"
  local vtag
  vtag="$(python3 - "$req" "__NODE_DIST__/index.json" <<'PYEOF'
import json, sys, urllib.request

req, idx_url = sys.argv[1].lower(), sys.argv[2]
r = urllib.request.Request(idx_url, headers={"User-Agent": "colab-cli-pad"})
with urllib.request.urlopen(r, timeout=15) as resp:
    items = json.loads(resp.read().decode("utf-8"))

chosen = None
if req == "lts":
    chosen = next((x["version"] for x in items if x.get("lts")), items[0]["version"])
elif req in ("latest", "current"):
    chosen = items[0]["version"]
else:
    norm = req if req.startswith("v") else f"v{req}"
    chosen = next((x["version"] for x in items if x["version"] == norm or x["version"].startswith(norm + ".")), None)

if not chosen:
    sys.exit(f"Node version '{req}' not found")
print(chosen)
PYEOF
)"
  local dest="$PAD_TC/node-$vtag"
  if [ ! -x "$dest/bin/node" ]; then
    local tmp
    tmp="$(mktemp -d "$PAD_TC/.tmp-node.XXXXXX")"
    curl -fsSL "__NODE_DIST__/$vtag/node-$vtag-linux-x64.tar.xz" | tar -xJ -C "$tmp" --strip-components=1
    rm -rf "$dest"
    mv "$tmp" "$dest"
  fi
  ln -sfn "$dest" "$PAD_TC/node-current"
  for b in node npm npx corepack; do
    if [ -e "$PAD_TC/node-current/bin/$b" ]; then
      ln -sfn "$PAD_TC/node-current/bin/$b" "$PAD_BIN/$b"
    fi
  done
}

install_c() {
  local flavor="${1:-zig}"
  case "$flavor" in
    zig|zig-cc|clang)
      if [ ! -x "$PAD_BIN/zig" ]; then install_zig latest; fi
      printf 'export CC="/content/scratch/.toolchains/bin/zig-cc"\nexport CXX="/content/scratch/.toolchains/bin/zig-c++"\n' > "$PAD_TC/c-env.sh"
      ;;
    gcc|gnu|native)
      printf 'export CC="gcc"\nexport CXX="g++"\n' > "$PAD_TC/c-env.sh"
      ;;
    *)
      echo "Unsupported C flavor '$flavor' (use c@zig or c@gcc)" >&2
      return 1
      ;;
  esac
}

install_python() {
  local req="${1:-3.13}"
  if ! command -v uv >/dev/null 2>&1; then
    curl -LsSf "__UV_INSTALL__" | env UV_INSTALL_DIR="$PAD_BIN" INSTALLER_NO_MODIFY_PATH=1 sh
  fi
  if [ "$req" != "system" ] && [ "$req" != "native" ]; then
    uv python install "$req"
    uv venv --python "$req" --allow-existing "$PAD_WORK/.venv"
  fi
}

start_bridge() {
  local bport="${1:-9932}"
  local btok="${2:-}"
  if [ -z "$btok" ]; then
    if [ -s "$PAD_TC/.bridge.token" ]; then
      btok="$(cat "$PAD_TC/.bridge.token")"
    else
      btok="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
    fi
  fi
  umask 077
  printf '%s' "$btok" > "$PAD_TC/.bridge.token"
  chmod 600 "$PAD_TC/.bridge.token" 2>/dev/null || true
  umask 022
  cat > "$PAD_TC/pad-bridge.py" <<'PYBRIDGE'
import base64, hmac, http.server, json, os, signal, socketserver, subprocess, sys, time

PORT = int(sys.argv[1])
TOKEN = sys.argv[2]
MAX_BODY_BYTES = 64 * 1024 * 1024
TC_DIR = "/content/scratch/.toolchains"
WORK_DIR = "/content/scratch/work"
PID_FILE = TC_DIR + "/.bridge.pid"
os.makedirs(TC_DIR, exist_ok=True)
os.makedirs(WORK_DIR, exist_ok=True)

if os.path.exists(PID_FILE):
    try:
        old_pid = int(open(PID_FILE).read().strip())
        if old_pid != os.getpid():
            os.kill(old_pid, signal.SIGTERM)
            for _ in range(15):
                time.sleep(0.05)
                os.kill(old_pid, 0)
            os.kill(old_pid, signal.SIGKILL)
    except Exception:
        pass

with open(PID_FILE, "w") as f:
    f.write(str(os.getpid()))

class ReusableTCPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    allow_reuse_address = True
    daemon_threads = True

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status, obj):
        raw = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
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
            kw = {"capture_output": True, "timeout": timeout}
            if inp is not None:
                kw["input"] = inp
            else:
                kw["stdin"] = subprocess.DEVNULL
            p = subprocess.run(["/bin/bash", "-c", cmd], **kw)
            self._send_json(200, {
                "code": p.returncode,
                "stdout_b64": base64.b64encode(p.stdout).decode("ascii"),
                "stderr_b64": base64.b64encode(p.stderr).decode("ascii"),
            })
        except subprocess.TimeoutExpired as e:
            out_b = e.stdout if isinstance(e.stdout, bytes) else b""
            err_b = (e.stderr if isinstance(e.stderr, bytes) else b"") + f"\nCommand timed out after {timeout}s".encode("utf-8")
            self._send_json(200, {
                "code": 124,
                "stdout_b64": base64.b64encode(out_b).decode("ascii"),
                "stderr_b64": base64.b64encode(err_b).decode("ascii"),
            })
        except Exception as e:
            self._send_json(500, {"error": str(e)})

ReusableTCPServer(("127.0.0.1", PORT), Handler).serve_forever()
PYBRIDGE

  if curl -fsS --max-time 1 -H "X-Colab-Pad-Token: $btok" "http://127.0.0.1:$bport/health" 2>/dev/null | grep -q '"status"'; then
    return 0
  fi
  fuser -k "${bport}/tcp" >/dev/null 2>&1 || true
  nohup python3 -u "$PAD_TC/pad-bridge.py" "$bport" "$btok" </dev/null >"$PAD_TC/bridge.log" 2>&1 &
}

cmd="${1:-warm}"
shift || true

case "$cmd" in
  win-shims)
    ensure_win_shims
    ;;
  bridge)
    start_bridge "${1:-9932}" "${2:-}"
    ;;
  warm)
    ensure_win_shims
    start_bridge 9932 ""
    if [ -f "$PAD_TC/.ready" ]; then exit 0; fi
    install_zig latest &
    p_zig=$!
    install_rust stable &
    p_rust=$!
    install_node lts &
    p_node=$!
    wait "$p_zig" "$p_rust" "$p_node"
    if [ ! -f "$PAD_TC/c-env.sh" ]; then
      printf 'export CC="gcc"\nexport CXX="g++"\n' > "$PAD_TC/c-env.sh"
    fi
    date -u +"%Y-%m-%dT%H:%M:%SZ" > "$PAD_TC/.ready"
    ;;
  use)
    for spec in "$@"; do
      kind="${spec%%@*}"
      ver="${spec#*@}"
      if [ "$ver" = "$spec" ]; then ver=""; fi
      case "$kind" in
        zig) install_zig "${ver:-latest}" ;;
        rust) install_rust "${ver:-stable}" ;;
        c) install_c "${ver:-zig}" ;;
        node) install_node "${ver:-lts}" ;;
        python) install_python "${ver:-3.13}" ;;
        *) echo "Unknown toolchain '$spec'" >&2; exit 1 ;;
      esac
    done
    ;;
  status)
    echo "[pad] Workspace: $PAD_WORK (ready=$( [ -f "$PAD_TC/.ready" ] && echo yes || echo warming ))"
    echo "  zig:    $(zig version 2>/dev/null || echo 'not loaded')"
    echo "  rust:   $(rustc --version 2>/dev/null || echo 'not loaded') | binstall: $(cargo-binstall -V 2>/dev/null || echo 'no')"
    echo "  c/cuda: $(gcc --version 2>/dev/null | head -n1 || echo 'none') (CC=${CC:-gcc}) | nvcc: $(nvcc --version 2>/dev/null | awk '/release/ {print $5}' | tr -d ',' || echo 'n/a')"
    echo "  node:   $(node -v 2>/dev/null || echo 'not loaded') | npm: $(npm -v 2>/dev/null || echo 'n/a')"
    echo "  python: $(python3 --version 2>/dev/null || echo 'none') | uv: $(uv --version 2>/dev/null || echo 'none')"
    echo "  system: $(nproc) vCPU(s) | disk free: $(df -h /content | awk 'NR==2 {print $4 " / " $2}')"
    ;;
esac
"#;

    tpl.replace("__ZIG_IDX__", zig_idx)
        .replace("__ZIG_MIRROR__", zig_mirror)
        .replace("__RUSTUP_URL__", rustup_url)
        .replace("__BINSTALL_URL__", binstall_url)
        .replace("__NODE_DIST__", node_dist)
        .replace("__UV_INSTALL__", uv_install)
}

pub fn build_autowarm_shell_cmd() -> String {
    format!(
        "mkdir -p {tc} {work} && if [ ! -f {ready} ]; then nohup flock -n {lock} nice -n 15 /bin/bash {script} warm </dev/null >{log} 2>&1 & fi",
        tc = REMOTE_PAD_TC,
        work = REMOTE_PAD_WORK,
        ready = REMOTE_PAD_READY,
        lock = REMOTE_PAD_LOCK,
        script = REMOTE_PAD_SCRIPT,
        log = REMOTE_PAD_LOG,
    )
}

pub async fn ensure_ctl_script(transport: &PadTransport) -> Result<()> {
    let check = format!(
        "if grep -q '# pad-ctl-v8' {REMOTE_PAD_SCRIPT} 2>/dev/null; then exit 0; fi; \
         mkdir -p {REMOTE_PAD_TC} {REMOTE_PAD_WORK} && cat > {REMOTE_PAD_SCRIPT} && chmod +x {REMOTE_PAD_SCRIPT}"
    );
    let script = generate_remote_pad_ctl_script();
    let res = transport
        .exec_bash_captured(&check, Some(script.as_bytes()), 25)
        .await?;
    if res.code != 0 {
        bail!("Failed staging remote pad-ctl.sh: {}", res.stderr.trim());
    }
    Ok(())
}

pub async fn bootstrap_remote_bridge_via_kernel(
    session_name: &str,
    params: &KernelFallbackParams,
    autowarm: bool,
) -> Result<String> {
    let ktx = PadTransport::Kernel {
        session_name: session_name.to_string(),
        params: params.clone(),
    };
    ensure_ctl_script(&ktx).await?;
    let bridge_tok = generate_pad_bridge_token();
    let cmd = if autowarm {
        format!(
            "/bin/bash {REMOTE_PAD_SCRIPT} bridge {REMOTE_PAD_BRIDGE_PORT} {bridge_tok} && {}",
            build_autowarm_shell_cmd()
        )
    } else {
        format!("/bin/bash {REMOTE_PAD_SCRIPT} bridge {REMOTE_PAD_BRIDGE_PORT} {bridge_tok}")
    };
    let res = ktx.exec_bash_captured(&cmd, None, 20).await?;
    if res.code != 0 {
        bail!(
            "Remote pad bridge bootstrap exited {}: {}",
            res.code,
            res.stderr.trim()
        );
    }
    Ok(bridge_tok)
}

pub async fn trigger_autowarm(transport: &PadTransport) -> Result<()> {
    ensure_ctl_script(transport).await?;
    let cmd = build_autowarm_shell_cmd();
    let _ = transport.exec_bash_captured(&cmd, None, 15).await?;
    Ok(())
}

pub fn resolve_pad_windows_arch_from(env_override: Option<&str>, host_arch: &str) -> &'static str {
    if let Some(raw) = env_override {
        match raw.trim().to_ascii_lowercase().as_str() {
            "arm64" | "aarch64" => return "aarch64",
            "x64" | "x86_64" | "amd64" => return "x86_64",
            _ => {}
        }
    }
    if host_arch.eq_ignore_ascii_case("aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

pub fn resolve_pad_windows_arch() -> &'static str {
    let env_val = std::env::var("COLAB_PAD_WIN_ARCH").ok();
    resolve_pad_windows_arch_from(env_val.as_deref(), std::env::consts::ARCH)
}

pub fn build_pad_run_shell_cmd(
    user_cmd: &str,
    rel_workdir: Option<&str>,
    windows_target: bool,
) -> Result<String> {
    build_pad_run_shell_cmd_for_arch(
        user_cmd,
        rel_workdir,
        windows_target,
        resolve_pad_windows_arch(),
    )
}

pub fn build_pad_run_shell_cmd_for_arch(
    user_cmd: &str,
    rel_workdir: Option<&str>,
    windows_target: bool,
    win_arch: &str,
) -> Result<String> {
    let sub = match rel_workdir {
        Some(r) => validate_safe_rel_path(r)?,
        None => String::new(),
    };
    let target_dir = if sub.is_empty() {
        REMOTE_PAD_WORK.to_string()
    } else {
        format!("{REMOTE_PAD_WORK}/{sub}")
    };
    let q_dir = shell_single_quote(&target_dir);

    let win_exports = if !windows_target {
        ""
    } else if win_arch.eq_ignore_ascii_case("aarch64") {
        "/bin/bash /content/scratch/.toolchains/pad-ctl.sh win-shims >/dev/null 2>&1 || true; \
         if [ -x /content/scratch/.toolchains/cargo/bin/rustup ]; then \
           /content/scratch/.toolchains/cargo/bin/rustup target add aarch64-pc-windows-gnullvm >/dev/null 2>&1 || true; \
         fi; \
         export CARGO_BUILD_TARGET='aarch64-pc-windows-gnullvm' \
         CARGO_TARGET_AARCH64_PC_WINDOWS_GNULLVM_LINKER='/content/scratch/.toolchains/bin/zig-cc-win' \
         CC_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-cc-win' \
         CXX_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-cxx-win' \
         AR_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-ar' \
         RANLIB_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-ranlib' \
         WIN_CC='/content/scratch/.toolchains/bin/zig-cc-win' \
         WIN_CXX='/content/scratch/.toolchains/bin/zig-cxx-win' \
         WIN_AR='/content/scratch/.toolchains/bin/zig-ar' \
         WIN_RANLIB='/content/scratch/.toolchains/bin/zig-ranlib' \
         COLAB_PAD_ZIG_WIN_TARGET='aarch64-windows-gnu' \
         COLAB_PAD_ZIG_TARGET='aarch64-windows'; "
    } else {
        "/bin/bash /content/scratch/.toolchains/pad-ctl.sh win-shims >/dev/null 2>&1 || true; \
         if [ -x /content/scratch/.toolchains/cargo/bin/rustup ]; then \
           /content/scratch/.toolchains/cargo/bin/rustup target add x86_64-pc-windows-gnu >/dev/null 2>&1 || true; \
         fi; \
         export CARGO_BUILD_TARGET='x86_64-pc-windows-gnu' \
         CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER='/content/scratch/.toolchains/bin/zig-cc-win' \
         CC_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-cc-win' \
         CXX_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-cxx-win' \
         AR_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-ar' \
         RANLIB_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-ranlib' \
         WIN_CC='/content/scratch/.toolchains/bin/zig-cc-win' \
         WIN_CXX='/content/scratch/.toolchains/bin/zig-cxx-win' \
         WIN_AR='/content/scratch/.toolchains/bin/zig-ar' \
         WIN_RANLIB='/content/scratch/.toolchains/bin/zig-ranlib' \
         COLAB_PAD_ZIG_WIN_TARGET='x86_64-windows-gnu' \
         COLAB_PAD_ZIG_TARGET='x86_64-windows'; "
    };

    Ok(format!(
        "mkdir -p {q_dir} && \
         if [ ! -f {ready} ] && [ -f {script} ]; then \
           echo '[pad] Waiting briefly for background toolchain unpack...' >&2; \
           flock -s {lock} true; \
         fi && \
         . {tc}/env.sh 2>/dev/null || true && \
         JOBS=$(( $(nproc) > 1 ? $(nproc) - 1 : 1 )) && \
         export CARGO_BUILD_JOBS=\"$JOBS\" CMAKE_BUILD_PARALLEL_LEVEL=\"$JOBS\" MAKEFLAGS=\"-j$JOBS\" && \
         {win_exports}cd {q_dir} && nice -n 10 /bin/bash -c {q_cmd}",
        ready = REMOTE_PAD_READY,
        script = REMOTE_PAD_SCRIPT,
        lock = REMOTE_PAD_LOCK,
        tc = REMOTE_PAD_TC,
        q_cmd = shell_single_quote(user_cmd),
    ))
}

pub fn build_pad_init_shell_cmd(template: PadTemplate, name_opt: Option<&str>) -> Result<String> {
    let sub = match name_opt {
        Some(n) => validate_safe_rel_path(n)?,
        None => String::new(),
    };
    let body = match template {
        PadTemplate::Rust => "if [ ! -f Cargo.toml ]; then cargo init --bin .; fi",
        PadTemplate::Zig => "if [ ! -f build.zig ]; then zig init; fi",
        PadTemplate::C => {
            "mkdir -p src && \
             if [ ! -f src/main.c ]; then printf '#include <stdio.h>\\n\\nint main(void) {\\n    printf(\"hello from colab scratchpad\\\\n\");\\n    return 0;\\n}\\n' > src/main.c; fi && \
             if [ ! -f Makefile ]; then printf 'CC ?= gcc\\nCFLAGS ?= -O2 -Wall -Wextra\\n\\nall: app\\napp: src/main.c\\n\\t$(CC) $(CFLAGS) -o app src/main.c\\nwin: src/main.c\\n\\tzig cc -target x86_64-windows-gnu -O2 -o app.exe src/main.c\\n' > Makefile; fi"
        }
        PadTemplate::Cuda => {
            "mkdir -p src && \
             if [ ! -f src/kernel.cu ]; then printf '#include <stdio.h>\\n#include <cuda_runtime.h>\\n\\n__global__ void hello_gpu(void) {\\n    if (threadIdx.x == 0) printf(\"GPU kernel thread 0 ready\\\\n\");\\n}\\n\\nint main(void) {\\n    hello_gpu<<<1, 32>>>();\\n    cudaDeviceSynchronize();\\n    return 0;\\n}\\n' > src/kernel.cu; fi && \
             if [ ! -f Makefile ]; then printf 'NVCC ?= nvcc\\n\\nall: kernel\\nkernel: src/kernel.cu\\n\\t$(NVCC) -O3 -o kernel src/kernel.cu\\n' > Makefile; fi"
        }
        PadTemplate::Node => {
            "if [ ! -f package.json ]; then npm init -y >/dev/null; fi && \
             if [ ! -f index.mjs ]; then printf 'console.log(\"hello from colab scratchpad\");\\n' > index.mjs; fi"
        }
        PadTemplate::Python => {
            "if [ ! -d .venv ]; then uv venv .venv; fi && \
             if [ ! -f main.py ]; then printf 'print(\"hello from colab scratchpad\")\\n' > main.py; fi"
        }
    };
    build_pad_run_shell_cmd(body, if sub.is_empty() { None } else { Some(&sub) }, false)
}

pub fn is_ignored_sync_dir(name: &str) -> bool {
    IGNORED_SYNC_DIRS
        .iter()
        .any(|d| d.eq_ignore_ascii_case(name))
}

pub fn collect_local_sync_files(
    root: &Path,
    max_total_bytes: u64,
) -> Result<Vec<(String, PathBuf, u64)>> {
    if !root.exists() {
        bail!("Local path '{}' does not exist.", root.display());
    }
    if root.is_file() {
        let len = root.metadata()?.len();
        if len > max_total_bytes {
            bail!(
                "File '{}' ({len} B) exceeds sync budget ({max_total_bytes} B).",
                root.display()
            );
        }
        let fname = root
            .file_name()
            .ok_or_else(|| anyhow!("Invalid file name"))?
            .to_string_lossy()
            .to_string();
        return Ok(vec![(fname, root.to_path_buf(), len)]);
    }

    let mut out = Vec::new();
    let mut acc_bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if ft.is_dir() {
                if !is_ignored_sync_dir(&name) {
                    stack.push(path);
                }
            } else if ft.is_file() {
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if len > 16 * 1024 * 1024 || acc_bytes + len > max_total_bytes {
                    continue;
                }
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(os) => Some(os.to_string_lossy().to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                if !rel.is_empty() {
                    acc_bytes += len;
                    out.push((rel, path, len));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub async fn push_files_to_pad(
    transport: &PadTransport,
    workspace_root: &Path,
    local_arg: Option<&str>,
    remote_sub: Option<&str>,
) -> Result<(usize, u64, String)> {
    let src_path = match local_arg {
        Some(p) => {
            let pb = PathBuf::from(p);
            if pb.is_absolute() {
                pb
            } else {
                workspace_root.join(pb)
            }
        }
        None => workspace_root.join(LOCAL_PAD_DEFAULT_DIR),
    };
    let files = collect_local_sync_files(&src_path, PAD_SYNC_MAX_BYTES)?;
    if files.is_empty() {
        bail!("No syncable files found in '{}'.", src_path.display());
    }

    let sub = match remote_sub {
        Some(r) => validate_safe_rel_path(r)?,
        None => String::new(),
    };
    let remote_dest = if sub.is_empty() {
        REMOTE_PAD_WORK.to_string()
    } else {
        format!("{REMOTE_PAD_WORK}/{sub}")
    };

    let mut total_bytes = 0u64;
    let mut items = Vec::with_capacity(files.len());
    for (rel, full, len) in &files {
        let raw = fs::read(full)?;
        total_bytes += *len;
        let is_exe = rel.ends_with(".sh");
        items.push(json!({
            "path": rel,
            "b64": B64_STD.encode(&raw),
            "exe": is_exe,
        }));
    }
    let payload = serde_json::to_vec(&items)?;
    let q_dest = shell_single_quote(&remote_dest);
    let unpack_cmd = format!(
        "python3 -c 'import base64, json, os, sys; \
         root = os.path.realpath(sys.argv[1]); os.makedirs(root, exist_ok=True); \
         items = json.loads(sys.stdin.buffer.read().decode(\"utf-8\")); \
         [(_ for _ in ()).throw(ValueError(it[\"path\"])) if not os.path.realpath(os.path.join(root, it[\"path\"])).startswith(root + os.sep) else (os.makedirs(os.path.dirname(os.path.join(root, it[\"path\"])), exist_ok=True), open(os.path.join(root, it[\"path\"]), \"wb\").write(base64.b64decode(it[\"b64\"])), os.chmod(os.path.join(root, it[\"path\"]), 0o755) if it.get(\"exe\") else None) for it in items]' {q_dest}"
    );

    let out = transport
        .exec_bash_captured(&unpack_cmd, Some(&payload), 120)
        .await?;
    if out.code != 0 {
        bail!("Push to remote scratchpad failed: {}", out.stderr.trim());
    }
    Ok((files.len(), total_bytes, remote_dest))
}

pub async fn pull_files_from_pad(
    transport: &PadTransport,
    workspace_root: &Path,
    remote_sub: Option<&str>,
    local_arg: Option<&str>,
) -> Result<(usize, u64, PathBuf)> {
    let sub = match remote_sub {
        Some(r) => validate_safe_rel_path(r)?,
        None => String::new(),
    };
    let remote_src = if sub.is_empty() {
        REMOTE_PAD_WORK.to_string()
    } else {
        format!("{REMOTE_PAD_WORK}/{sub}")
    };

    let dst_root = match local_arg {
        Some(p) => {
            let pb = PathBuf::from(p);
            if pb.is_absolute() {
                pb
            } else {
                workspace_root.join(pb)
            }
        }
        None => {
            let base = workspace_root.join(LOCAL_PAD_DEFAULT_DIR);
            if sub.is_empty() {
                base
            } else {
                base.join(&sub)
            }
        }
    };

    let pack_py = r#"import base64, json, os, stat, sys

src = sys.argv[1]
skip_elf = len(sys.argv) > 2 and sys.argv[2] == "1"
if not os.path.exists(src):
    print("[]")
    sys.exit(0)

ignored = {".git", ".hg", ".svn", ".colab", "node_modules", ".venv", "venv", "__pycache__",
           ".pytest_cache", ".mypy_cache", ".ruff_cache", ".zig-cache", "zig-cache",
           ".next", ".nuxt", ".turbo", "CMakeFiles"}
skip_exts = (".pdb", ".ilk", ".obj", ".o", ".rlib", ".rmeta", ".d", ".pyc", ".a.tmp")
budget = 48 * 1024 * 1024
used = 0
out = []

def emit_file(rel_path, full_path, max_single):
    global used
    low = full_path.lower()
    if low.endswith(skip_exts):
        return
    try:
        st = os.stat(full_path)
    except OSError:
        return
    if not stat.S_ISREG(st.st_mode) or st.st_size > max_single or used + st.st_size > budget:
        return
    with open(full_path, "rb") as f:
        data = f.read()
    if skip_elf and len(data) >= 4 and data[:4] == b"\x7fELF":
        return
    used += len(data)
    out.append({"path": rel_path.replace("\\", "/"), "b64": base64.b64encode(data).decode("ascii")})

if os.path.isfile(src):
    emit_file(os.path.basename(src), src, 24 * 1024 * 1024)
else:
    for cur, dirs, files in os.walk(src):
        rel_dir = os.path.relpath(cur, src).replace("\\", "/")
        if rel_dir == ".":
            rel_dir = ""
        kept = []
        for d in sorted(dirs):
            if d in ignored:
                continue
            if d == "target":
                troot = os.path.join(cur, d)
                for rdir_rel in (
                    "release",
                    "debug",
                    "x86_64-pc-windows-gnu/release",
                    "x86_64-pc-windows-gnu/debug",
                    "aarch64-pc-windows-gnullvm/release",
                    "aarch64-pc-windows-gnullvm/debug",
                ):
                    rdir = os.path.join(troot, rdir_rel)
                    if not os.path.isdir(rdir):
                        continue
                    for fn in sorted(os.listdir(rdir)):
                        fp = os.path.join(rdir, fn)
                        if not os.path.isfile(fp):
                            continue
                        low_fn = fn.lower()
                        if low_fn.endswith(skip_exts):
                            continue
                        is_win_bin = low_fn.endswith((".exe", ".dll", ".dll.a", ".lib"))
                        is_unix_exec = (not skip_elf) and ("." not in fn) and os.access(fp, os.X_OK)
                        if is_win_bin or is_unix_exec:
                            rp = f"{rel_dir}/target/{rdir_rel}/{fn}".lstrip("/")
                            emit_file(rp, fp, 24 * 1024 * 1024)
                continue
            kept.append(d)
        dirs[:] = kept
        for fn in sorted(files):
            fp = os.path.join(cur, fn)
            rp = f"{rel_dir}/{fn}".lstrip("/") if rel_dir else fn
            emit_file(rp, fp, 16 * 1024 * 1024)

print(json.dumps(out))
"#;
    let q_src = shell_single_quote(&remote_src);
    let skip_elf_flag = if cfg!(windows) { "1" } else { "0" };
    let cmd = format!("python3 - {q_src} {skip_elf_flag}");
    let res = transport
        .exec_bash_captured(&cmd, Some(pack_py.as_bytes()), 120)
        .await?;
    if res.code != 0 {
        bail!("Pull from remote scratchpad failed: {}", res.stderr.trim());
    }

    let items: Vec<Value> = serde_json::from_str(res.stdout.trim())
        .context("Failed decoding pulled scratchpad manifest")?;
    if items.is_empty() {
        return Ok((0, 0, dst_root));
    }

    fs::create_dir_all(&dst_root)?;
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for item in items {
        let Some(rel_raw) = item.get("path").and_then(Value::as_str) else {
            continue;
        };
        let safe_rel = validate_safe_rel_path(rel_raw)?;
        if safe_rel.is_empty() {
            continue;
        }
        let Some(b64_str) = item.get("b64").and_then(Value::as_str) else {
            continue;
        };
        let bytes = B64_STD.decode(b64_str)?;
        let out_path = dst_root.join(safe_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&out_path, &bytes)?;
        count += 1;
        total_bytes += bytes.len() as u64;
    }
    Ok((count, total_bytes, dst_root))
}

pub async fn execute_pad_repl_command(
    cmd: &PadReplCommand,
    transport: &PadTransport,
    workspace_root: &Path,
) -> Result<()> {
    match cmd {
        PadReplCommand::Help => {
            eprintln!("{}", format_pad_help());
        }
        PadReplCommand::Status => {
            ensure_ctl_script(transport).await?;
            let status_cmd = format!(
                "/bin/bash {REMOTE_PAD_SCRIPT} status && echo '  files:' && \
                 (cd {REMOTE_PAD_WORK} && find . -maxdepth 2 -not -path '*/.*' -not -path './target*' -not -path './node_modules*' | head -n 30)"
            );
            let _ = transport.exec_bash_streaming(&status_cmd, 45).await?;
        }
        PadReplCommand::Use(specs) => {
            ensure_ctl_script(transport).await?;
            let args: Vec<String> = specs
                .iter()
                .map(|s| shell_single_quote(&s.to_ctl_arg()))
                .collect();
            eprintln!(
                "[pad] Provisioning prebuilt toolchain(s) on '{}': {} ...",
                transport.session_label(),
                specs
                    .iter()
                    .map(ToolchainSpec::to_ctl_arg)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let sh = format!(
                "flock {REMOTE_PAD_LOCK} /bin/bash {REMOTE_PAD_SCRIPT} use {}",
                args.join(" ")
            );
            let code = transport.exec_bash_streaming(&sh, 300).await?;
            if code != 0 {
                bail!("Toolchain installation exited with status {code}.");
            }
            let _ = transport
                .exec_bash_streaming(&format!("/bin/bash {REMOTE_PAD_SCRIPT} status"), 30)
                .await;
        }
        PadReplCommand::Add(pkgs) => {
            ensure_ctl_script(transport).await?;
            let joined = pkgs
                .iter()
                .map(PadPackageSpec::to_shell_snippet)
                .collect::<Vec<_>>()
                .join(" && ");
            let sh = build_pad_run_shell_cmd(&joined, None, false)?;
            let code = transport.exec_bash_streaming(&sh, 300).await?;
            if code != 0 {
                bail!("Package installation exited with status {code}.");
            }
        }
        PadReplCommand::Clone { spec } => {
            let sh = build_pad_run_shell_cmd(&spec.to_shell_snippet(), None, false)?;
            let code = transport.exec_bash_streaming(&sh, 180).await?;
            if code != 0 {
                bail!("Git clone exited with status {code}.");
            }
        }
        PadReplCommand::Init { template, name } => {
            ensure_ctl_script(transport).await?;
            let sh = build_pad_init_shell_cmd(*template, name.as_deref())?;
            let code = transport.exec_bash_streaming(&sh, 120).await?;
            if code != 0 {
                bail!("Scratchpad template init exited with status {code}.");
            }
            eprintln!(
                "[pad] Initialized {:?} workspace in {}{}.",
                template,
                REMOTE_PAD_WORK,
                name.as_deref().map(|n| format!("/{n}")).unwrap_or_default()
            );
        }
        PadReplCommand::Run {
            command,
            windows_target,
            auto_pull,
        } => {
            ensure_ctl_script(transport).await?;
            let sh = build_pad_run_shell_cmd(command, None, *windows_target)?;
            let code = transport.exec_bash_streaming(&sh, 600).await?;
            if code != 0 {
                eprintln!("[pad] Command exited with status {code}.");
            } else if *auto_pull {
                let (cnt, bytes, dst) =
                    pull_files_from_pad(transport, workspace_root, None, None).await?;
                eprintln!(
                    "[pad] Exit 0 -> auto-pulled {cnt} file(s) ({bytes} bytes) to '{}'.",
                    dst.display()
                );
            }
        }
        PadReplCommand::Push { local, remote } => {
            let (cnt, bytes, dest) = push_files_to_pad(
                transport,
                workspace_root,
                local.as_deref(),
                remote.as_deref(),
            )
            .await?;
            eprintln!(
                "[pad] Pushed {cnt} clean file(s) ({bytes} bytes) -> {}:{dest}",
                transport.session_label()
            );
        }
        PadReplCommand::Pull { remote, local } => {
            let (cnt, bytes, dst) = pull_files_from_pad(
                transport,
                workspace_root,
                remote.as_deref(),
                local.as_deref(),
            )
            .await?;
            if cnt == 0 {
                eprintln!("[pad] Remote scratchpad is empty (0 files pulled).");
            } else {
                eprintln!(
                    "[pad] Pulled {cnt} file(s) ({bytes} bytes) -> '{}'.",
                    dst.display()
                );
            }
        }
        PadReplCommand::Ls { subpath } => {
            let target = match subpath {
                Some(s) => format!("{REMOTE_PAD_WORK}/{s}"),
                None => REMOTE_PAD_WORK.to_string(),
            };
            let q = shell_single_quote(&target);
            let sh = format!(
                "mkdir -p {q} && cd {q} && find . -maxdepth 3 -not -path '*/.git*' -not -path './target/debug*' -not -path './node_modules*' | sort | head -n 120"
            );
            let _ = transport.exec_bash_streaming(&sh, 30).await?;
        }
        PadReplCommand::Clean => {
            let sh = format!(
                "rm -rf {REMOTE_PAD_WORK} && mkdir -p {REMOTE_PAD_WORK} && echo '[pad] Cleared {REMOTE_PAD_WORK} (prebuilt toolchains kept warm).'"
            );
            let _ = transport.exec_bash_streaming(&sh, 30).await?;
        }
        PadReplCommand::Auto { .. } | PadReplCommand::Win { .. } => {}
    }
    Ok(())
}

pub fn pad_tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "pad_write",
                "description": "Write or overwrite a UTF-8 source/config file inside the remote Colab scratchpad (/content/scratch/work).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative file path inside /content/scratch/work (e.g. 'src/main.rs', 'build.zig', 'src/app.c')."
                        },
                        "content": {
                            "type": "string",
                            "description": "Complete file contents to write."
                        }
                    },
                    "required": ["path", "content"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "pad_exec",
                "description": "Run a build, test, package install, or benchmark command inside the remote Colab Linux/CUDA scratchpad (/content/scratch/work) with prebuilt Rust (cargo/rustc/cargo-binstall), Zig (zig/zig-cc), GCC/CMake/NVCC, Node/npm, Python/uv, and Git.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "Shell command to execute inside /content/scratch/work (e.g. 'cargo test', 'zig test src/main.zig', 'gcc -O2 src/main.c -o app && ./app')."
                        },
                        "workdir": {
                            "type": "string",
                            "description": "Optional relative subdirectory inside /content/scratch/work."
                        },
                        "windows_target": {
                            "type": "boolean",
                            "description": "Set true when cross-compiling Rust/C/C++ to a native Windows .exe or .dll matching the host architecture (x86_64-pc-windows-gnu or aarch64-pc-windows-gnullvm via zig-cc-win / zig-cxx-win, overridable via COLAB_PAD_WIN_ARCH=x64|arm64)."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "description": "Optional command timeout in seconds (10..=1800, default 180)."
                        }
                    },
                    "required": ["command"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "pad_read",
                "description": "Read a text file from the remote Colab scratchpad (/content/scratch/work).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative path inside /content/scratch/work."
                        }
                    },
                    "required": ["path"]
                }
            }
        }
    ])
}

pub fn summarize_pad_tool_args(raw_args: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw_args) {
        if let Some(p) = val
            .get("path")
            .or_else(|| val.get("command"))
            .and_then(Value::as_str)
        {
            let compact: String = p.chars().take(72).collect();
            return format!("{compact:?}");
        }
    }
    let trimmed = raw_args.trim();
    if trimmed.chars().count() > 72 {
        let head: String = trimmed.chars().take(72).collect();
        format!("{head}...")
    } else {
        trimmed.to_string()
    }
}

pub async fn execute_pad_tool(
    transport: &PadTransport,
    tool_name: &str,
    raw_args: &str,
) -> (String, String) {
    let args: Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("Invalid JSON tool arguments: {e}");
            return (msg.clone(), msg);
        }
    };

    match tool_name {
        "pad_write" => {
            let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
                let msg = "Missing required 'path' parameter for pad_write.".to_string();
                return (msg.clone(), msg);
            };
            let Some(content) = args.get("content").and_then(Value::as_str) else {
                let msg = "Missing required 'content' parameter for pad_write.".to_string();
                return (msg.clone(), msg);
            };
            let rel = match validate_safe_rel_path(raw_path) {
                Ok(s) if !s.is_empty() => s,
                Ok(_) => {
                    let msg = "pad_write requires a file path, not workspace root.".to_string();
                    return (msg.clone(), msg);
                }
                Err(e) => {
                    let msg = format!("pad_write blocked path: {e}");
                    return (msg.clone(), msg);
                }
            };
            let full = format!("{REMOTE_PAD_WORK}/{rel}");
            let parent = full
                .rsplit_once('/')
                .map(|(p, _)| p)
                .unwrap_or(REMOTE_PAD_WORK);
            let cmd = format!(
                "mkdir -p {} && cat > {}",
                shell_single_quote(parent),
                shell_single_quote(&full)
            );
            match transport
                .exec_bash_captured(&cmd, Some(content.as_bytes()), 30)
                .await
            {
                Ok(res) if res.code == 0 => {
                    let summary = format!("wrote {rel} ({} B)", content.len());
                    (format!("Wrote {} bytes to {full}.", content.len()), summary)
                }
                Ok(res) => {
                    let msg = format!(
                        "pad_write failed (exit {}): {}",
                        res.code,
                        res.stderr.trim()
                    );
                    (msg.clone(), msg)
                }
                Err(e) => {
                    let msg = format!("pad_write error: {e}");
                    (msg.clone(), msg)
                }
            }
        }
        "pad_exec" => {
            let Some(command) = args.get("command").and_then(Value::as_str) else {
                let msg = "Missing required 'command' parameter for pad_exec.".to_string();
                return (msg.clone(), msg);
            };
            let workdir = args.get("workdir").and_then(Value::as_str);
            let _ = ensure_ctl_script(transport).await;
            let win_tgt = args
                .get("windows_target")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let pad_timeout = clamp_tool_timeout_secs(
                args.get("timeout_secs").and_then(Value::as_u64),
                DEFAULT_PAD_EXEC_TIMEOUT_SECS,
            );
            let sh = match build_pad_run_shell_cmd(command, workdir, win_tgt) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("pad_exec invalid workdir: {e}");
                    return (msg.clone(), msg);
                }
            };
            match transport.exec_bash_captured(&sh, None, pad_timeout).await {
                Ok(res) => {
                    let err_first = res
                        .stderr
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("");
                    let preview: String = err_first.chars().take(80).collect();
                    let combined = if res.stderr.trim().is_empty() {
                        res.stdout
                    } else if res.stdout.trim().is_empty() {
                        res.stderr
                    } else {
                        format!("STDOUT:\n{}\n\nSTDERR:\n{}", res.stdout, res.stderr)
                    };
                    let (trunc, _) =
                        crate::browse::truncate_utf8_bytes(&combined, PAD_TOOL_MAX_OUTPUT_BYTES);
                    let summary = if res.code != 0 && !preview.is_empty() {
                        format!("exit {} ({} B): {preview}", res.code, trunc.len())
                    } else {
                        format!("exit {} ({} B)", res.code, trunc.len())
                    };
                    let report = format!("Exit code: {}\n{}", res.code, trunc);
                    (report, summary)
                }
                Err(e) => {
                    let msg = format!("pad_exec error: {e}");
                    (msg.clone(), msg)
                }
            }
        }
        "pad_read" => {
            let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
                let msg = "Missing required 'path' parameter for pad_read.".to_string();
                return (msg.clone(), msg);
            };
            let rel = match validate_safe_rel_path(raw_path) {
                Ok(s) if !s.is_empty() => s,
                _ => {
                    let msg = format!("Invalid file path '{raw_path}' for pad_read.");
                    return (msg.clone(), msg);
                }
            };
            let full = format!("{REMOTE_PAD_WORK}/{rel}");
            let cmd = format!("cat {}", shell_single_quote(&full));
            match transport.exec_bash_captured(&cmd, None, 30).await {
                Ok(res) if res.code == 0 => {
                    let (trunc, _) =
                        crate::browse::truncate_utf8_bytes(&res.stdout, PAD_TOOL_MAX_OUTPUT_BYTES);
                    let summary = format!("read {rel} ({} B)", trunc.len());
                    (trunc, summary)
                }
                Ok(res) => {
                    let msg = format!("pad_read failed (exit {}): {}", res.code, res.stderr.trim());
                    (msg.clone(), msg)
                }
                Err(e) => {
                    let msg = format!("pad_read error: {e}");
                    (msg.clone(), msg)
                }
            }
        }
        other => {
            let msg =
                format!("Unknown pad tool '{other}'. Supported: pad_write, pad_exec, pad_read.");
            (msg.clone(), msg)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinReplCommand {
    Help,
    Status,
    Toggle {
        enable: Option<bool>,
        save: bool,
    },
    Timeout {
        secs: Option<u64>,
        save: bool,
    },
    Pull {
        remote_sub: Option<String>,
        local_dst: Option<String>,
    },
    Push {
        sub: Option<String>,
    },
    Run {
        pull_before: bool,
        push_after: bool,
        root_mode: bool,
        workdir: Option<String>,
        timeout_secs: Option<u64>,
        command: String,
    },
}

impl WinReplCommand {
    pub fn parse(input: &str) -> Option<Result<Self>> {
        let trimmed = input.trim();
        if !trimmed.eq_ignore_ascii_case("/win") && !trimmed.starts_with("/win ") {
            return None;
        }
        let tail = trimmed
            .split_once(char::is_whitespace)
            .map(|(_, t)| t.trim())
            .unwrap_or("");
        if tail.is_empty() || tail.eq_ignore_ascii_case("--save") {
            return Some(Ok(Self::Toggle {
                enable: None,
                save: tail.eq_ignore_ascii_case("--save"),
            }));
        }
        let (sub_raw, rest_raw) = match tail.split_once(char::is_whitespace) {
            Some((s, r)) => (s, r.trim()),
            None => (tail, ""),
        };
        let sub = sub_raw.to_ascii_lowercase();
        Some(match sub.as_str() {
            "help" | "-h" | "--help" | "?" => Ok(Self::Help),
            "status" | "st" | "ls" => Ok(Self::Status),
            "on" | "true" | "1" | "off" | "false" | "0" => {
                let mut enable = Some(matches!(sub.as_str(), "on" | "true" | "1"));
                let mut save = false;
                for tok in rest_raw.split_whitespace() {
                    match tok.to_ascii_lowercase().as_str() {
                        "--save" => save = true,
                        "on" | "true" | "1" => enable = Some(true),
                        "off" | "false" | "0" => enable = Some(false),
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /win [on|off] [--save] (unexpected '{other}')"
                            )))
                        }
                    }
                }
                Ok(Self::Toggle { enable, save })
            }
            "timeout" => {
                let mut secs: Option<u64> = None;
                let mut save = false;
                for tok in rest_raw.split_whitespace() {
                    if tok.eq_ignore_ascii_case("--save") {
                        save = true;
                    } else if let Ok(v) = tok.parse::<u64>() {
                        if !(10..=1800).contains(&v) {
                            return Some(Err(anyhow!(
                                "Usage: /win timeout <10..1800> [--save] (got {v}s)"
                            )));
                        }
                        secs = Some(v);
                    } else {
                        return Some(Err(anyhow!(
                            "Usage: /win timeout [<10..1800>] [--save] (unexpected '{tok}')"
                        )));
                    }
                }
                Ok(Self::Timeout { secs, save })
            }
            "pull" => {
                let parts: Vec<&str> = rest_raw.split_whitespace().collect();
                if parts.len() > 2 {
                    Err(anyhow!("Usage: /win pull [remote_subpath] [local_dst]"))
                } else {
                    Ok(Self::Pull {
                        remote_sub: parts.first().map(|s| (*s).to_string()),
                        local_dst: parts.get(1).map(|s| (*s).to_string()),
                    })
                }
            }
            "push" => {
                let parts: Vec<&str> = rest_raw.split_whitespace().collect();
                if parts.len() > 1 {
                    Err(anyhow!("Usage: /win push [subpath]"))
                } else {
                    Ok(Self::Push {
                        sub: parts.first().map(|s| (*s).to_string()),
                    })
                }
            }
            "run" | "exec" => {
                let mut pull_before = false;
                let mut push_after = false;
                let mut root_mode = false;
                let mut workdir: Option<String> = None;
                let mut timeout_secs: Option<u64> = None;
                let mut rem = rest_raw;
                loop {
                    let r = rem.trim_start();
                    if let Some(after) = r.strip_prefix("--pull") {
                        if after.is_empty() || after.starts_with(char::is_whitespace) {
                            pull_before = true;
                            rem = after;
                            continue;
                        }
                    }
                    if let Some(after) = r.strip_prefix("--push") {
                        if after.is_empty() || after.starts_with(char::is_whitespace) {
                            push_after = true;
                            rem = after;
                            continue;
                        }
                    }
                    if let Some(after) = r.strip_prefix("--root") {
                        if after.is_empty() || after.starts_with(char::is_whitespace) {
                            root_mode = true;
                            rem = after;
                            continue;
                        }
                    }
                    if let Some(after) = r.strip_prefix("--workdir") {
                        if after.starts_with(char::is_whitespace) {
                            let after_ws = after.trim_start();
                            if let Some((w, tail_cmd)) = after_ws.split_once(char::is_whitespace) {
                                workdir = Some(w.to_string());
                                rem = tail_cmd;
                                continue;
                            } else {
                                return Some(Err(anyhow!(
                                    "Usage: /win run [--pull] [--push] [--root] [--workdir <dir>] [--timeout <secs>] <command>"
                                )));
                            }
                        }
                    }
                    if let Some(after) = r.strip_prefix("--timeout") {
                        if after.starts_with(char::is_whitespace) {
                            let after_ws = after.trim_start();
                            if let Some((t_str, tail_cmd)) =
                                after_ws.split_once(char::is_whitespace)
                            {
                                match t_str.parse::<u64>() {
                                    Ok(v) if (10..=1800).contains(&v) => {
                                        timeout_secs = Some(v);
                                        rem = tail_cmd;
                                        continue;
                                    }
                                    _ => {
                                        let err = anyhow!(
                                            "Invalid --timeout '{t_str}' (expected 10..=1800s)"
                                        );
                                        return Some(Err(err));
                                    }
                                }
                            } else {
                                return Some(Err(anyhow!(
                                    "Usage: /win run [--pull] [--push] [--root] [--workdir <dir>] [--timeout <secs>] <command>"
                                )));
                            }
                        }
                    }
                    rem = r;
                    break;
                }
                if rem.trim().is_empty() {
                    Err(anyhow!(
                        "Usage: /win run [--pull] [--push] [--root] [--workdir <dir>] [--timeout <secs>] <powershell-cmd>"
                    ))
                } else {
                    Ok(Self::Run {
                        pull_before,
                        push_after,
                        root_mode,
                        workdir,
                        timeout_secs,
                        command: rem.trim().to_string(),
                    })
                }
            }
            other => Err(anyhow!(
                "Unknown /win subcommand '{other}'. Run `/win help` for options."
            )),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevReplCommand {
    Help,
    Status,
    Toggle { enable: Option<bool>, save: bool },
    Root { enable: Option<bool>, save: bool },
}

impl DevReplCommand {
    pub fn parse(input: &str) -> Option<Result<Self>> {
        let trimmed = input.trim();
        if !trimmed.eq_ignore_ascii_case("/dev") && !trimmed.starts_with("/dev ") {
            return None;
        }
        let tail = trimmed
            .split_once(char::is_whitespace)
            .map(|(_, t)| t.trim())
            .unwrap_or("");
        if tail.is_empty() || tail.eq_ignore_ascii_case("--save") {
            return Some(Ok(Self::Toggle {
                enable: None,
                save: tail.eq_ignore_ascii_case("--save"),
            }));
        }
        let (sub_raw, rest_raw) = match tail.split_once(char::is_whitespace) {
            Some((s, r)) => (s, r.trim()),
            None => (tail, ""),
        };
        let sub = sub_raw.to_ascii_lowercase();
        Some(match sub.as_str() {
            "help" | "-h" | "--help" | "?" => Ok(Self::Help),
            "status" | "st" => Ok(Self::Status),
            "on" | "true" | "1" | "off" | "false" | "0" => {
                let mut enable = Some(matches!(sub.as_str(), "on" | "true" | "1"));
                let mut save = false;
                for tok in rest_raw.split_whitespace() {
                    match tok.to_ascii_lowercase().as_str() {
                        "--save" => save = true,
                        "on" | "true" | "1" => enable = Some(true),
                        "off" | "false" | "0" => enable = Some(false),
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /dev [status|on|off|root] [--save] (unexpected '{other}')"
                            )))
                        }
                    }
                }
                Ok(Self::Toggle { enable, save })
            }
            "root" => {
                let mut enable: Option<bool> = None;
                let mut save = false;
                for tok in rest_raw.split_whitespace() {
                    match tok.to_ascii_lowercase().as_str() {
                        "--save" => save = true,
                        "on" | "true" | "1" => enable = Some(true),
                        "off" | "false" | "0" => enable = Some(false),
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /dev root [on|off] [--save] (unexpected '{other}')"
                            )))
                        }
                    }
                }
                Ok(Self::Root { enable, save })
            }
            other => Err(anyhow!(
                "Unknown /dev subcommand '{other}'. Run `/dev help` for options."
            )),
        })
    }
}

pub fn format_dev_help() -> &'static str {
    "[dev] Developer Mode Telemetry & Workspace-Root Execution:\n\
     \x20 /dev [on|off] [--save]      Toggle per-hop tool latency & mux transport telemetry (env COLAB_DEV=0|1)\n\
     \x20 /dev status                 Inspect active mux bridge, keepalive, local .colab/pad binaries, and flags\n\
     \x20 /dev root [on|off] [--save] Allow autonomous LLM `win_exec(root=true)` inside repo workspace root"
}

pub fn format_win_help() -> &'static str {
    "[win] Local Windows Host Execution & Sync (.colab/pad):\n\
     \x20 /win [on|off] [--save]             Toggle autonomous LLM `win_exec` tool (env COLAB_WIN_EXEC=0|1)\n\
     \x20 /win status                        Inspect local .colab/pad files, .exe/.dll binaries, and timeout\n\
     \x20 /win run [--pull] [--push] [--root] [--workdir <dir>] [--timeout <s>] <cmd>\n\
     \x20                                    Run a local PowerShell/.exe command in .colab/pad (or repo root with --root)\n\
     \x20 /win pull [remote_sub] [local_dst] Pull clean sources + Windows .exe/.dll artifacts from Colab\n\
     \x20 /win push [subpath]                Push clean local .colab/pad files up to /content/scratch/work\n\
     \x20 /win timeout [<10..1800>] [--save] View or set default win_exec timeout in seconds (default: 120s)"
}

pub fn inspect_local_pad_sandbox(
    workspace_root: &Path,
) -> (PathBuf, bool, usize, u64, Vec<String>) {
    let base = workspace_root.join(LOCAL_PAD_DEFAULT_DIR);
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    let mut binaries = Vec::new();
    let exists = base.exists();
    if exists {
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let p = entry.path();
                if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_file() {
                    total_files += 1;
                    let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    total_bytes += sz;
                    let rel = p
                        .strip_prefix(&base)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let low = rel.to_ascii_lowercase();
                    if (low.ends_with(".exe") || low.ends_with(".dll")) && binaries.len() < 16 {
                        binaries.push(format!("{rel} ({sz} B)"));
                    }
                }
            }
        }
    }
    (base, exists, total_files, total_bytes, binaries)
}

pub fn format_local_win_status(
    workspace_root: &Path,
    win_auto_enabled: bool,
    timeout_secs: u64,
) -> String {
    let base = workspace_root.join(LOCAL_PAD_DEFAULT_DIR);
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    let mut binaries = Vec::new();

    if base.exists() {
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let p = entry.path();
                if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_file() {
                    total_files += 1;
                    let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    total_bytes += sz;
                    let rel = p
                        .strip_prefix(&base)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let low = rel.to_ascii_lowercase();
                    if (low.ends_with(".exe") || low.ends_with(".dll")) && binaries.len() < 16 {
                        binaries.push(format!("{rel} ({sz} B)"));
                    }
                }
            }
        }
    }

    let bin_summary = if binaries.is_empty() {
        "none".to_string()
    } else {
        format!("\n    {}", binaries.join("\n    "))
    };
    format!(
        "[win] Local working dir: {} (exists={})\n\
         \x20 auto tool: {} | default timeout: {}s | files: {} ({} bytes)\n\
         \x20 Windows binaries (.exe/.dll): {}",
        base.display(),
        if base.exists() { "yes" } else { "no" },
        if win_auto_enabled { "on" } else { "off" },
        timeout_secs,
        total_files,
        total_bytes,
        bin_summary
    )
}

pub fn win_tool_definitions() -> Value {
    win_tool_definitions_for_mode(false)
}

pub fn win_tool_definitions_for_mode(allow_workspace_root: bool) -> Value {
    let mut props = json!({
        "command": {
            "type": "string",
            "description": "PowerShell command or relative .exe invocation to run inside .colab/pad (or workspace root when root=true)."
        },
        "workdir": {
            "type": "string",
            "description": "Optional relative subdirectory inside .colab/pad (or workspace root when root=true) used as the process working directory."
        },
        "sync_from_pad": {
            "type": "boolean",
            "description": "When true, pulls latest clean sources and Windows .exe/.dll artifacts from the remote Colab scratchpad into .colab/pad before executing."
        },
        "sync_to_pad": {
            "type": "boolean",
            "description": "When true, pushes clean source/data files from .colab/pad (or sync_subpath / workdir) back up to /content/scratch/work on Colab after executing."
        },
        "sync_subpath": {
            "type": "string",
            "description": "Optional relative subdirectory inside /content/scratch/work (e.g. 'torture_suite/ffi_win_cli') to scope sync_from_pad / sync_to_pad instead of syncing the entire scratchpad."
        },
        "timeout_secs": {
            "type": "integer",
            "description": "Optional command timeout in seconds (10..=1800, default 120)."
        }
    });
    if allow_workspace_root {
        if let Some(obj) = props.as_object_mut() {
            obj.insert(
                "root".to_string(),
                json!({
                    "type": "boolean",
                    "description": "Developer Mode: when true, execute relative to the repository workspace root instead of .colab/pad."
                }),
            );
        }
    }
    json!([
        {
            "type": "function",
            "function": {
                "name": "win_exec",
                "description": "Execute a PowerShell command or cross-compiled Windows binary (.exe) / shared library (.dll via Add-Type P/Invoke) natively on the local Windows host inside .colab/pad. Supports bidirectional sync (sync_from_pad / sync_to_pad), targeted subdirectory sync (sync_subpath), and configurable timeout_secs.",
                "parameters": {
                    "type": "object",
                    "properties": props,
                    "required": ["command"]
                }
            }
        }
    ])
}

pub fn summarize_win_tool_args(raw_args: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw_args) {
        let cmd = val.get("command").and_then(Value::as_str).unwrap_or("");
        let sync_from = val
            .get("sync_from_pad")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sync_to = val
            .get("sync_to_pad")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sub = val
            .get("sync_subpath")
            .and_then(Value::as_str)
            .unwrap_or("");
        let compact: String = cmd.chars().take(60).collect();
        let sub_tag = if sub.is_empty() {
            String::new()
        } else {
            format!("({sub})")
        };
        return match (sync_from, sync_to) {
            (true, true) => format!("{compact:?}, sync=pull+push{sub_tag}"),
            (true, false) => format!("{compact:?}, sync=pull{sub_tag}"),
            (false, true) => format!("{compact:?}, sync=push{sub_tag}"),
            (false, false) => format!("{compact:?}"),
        };
    }
    summarize_pad_tool_args(raw_args)
}

fn should_skip_pad_push_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".zig-cache"
            | "zig-cache"
            | "zig-out"
            | "__pycache__"
            | ".venv"
            | "venv"
    )
}

fn should_skip_pad_push_file(name: &str, data: &[u8]) -> bool {
    let lower = name.to_ascii_lowercase();
    if [
        ".exe", ".dll", ".pdb", ".obj", ".o", ".ilk", ".lib", ".exp", ".a", ".so", ".dylib",
        ".rlib", ".rmeta", ".pyc", ".d",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    data.len() >= 4 && &data[..4] == b"\x7fELF"
}

pub type PadPushEntry = (String, Vec<u8>);

pub fn collect_local_pad_push_entries(
    base_pad_dir: &Path,
    scan_dir: &Path,
) -> Result<(Vec<PadPushEntry>, usize)> {
    const MAX_SINGLE_FILE_BYTES: usize = 8 * 1024 * 1024;
    const MAX_TOTAL_PUSH_BYTES: usize = 24 * 1024 * 1024;

    let mut stack = vec![scan_dir.to_path_buf()];
    let mut out = Vec::new();
    let mut total_bytes: usize = 0;

    while let Some(dir) = stack.pop() {
        if !dir.exists() {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(&dir)?.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().to_string();
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if !should_skip_pad_push_dir(&fname) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let meta = entry.metadata()?;
            if meta.len() as usize > MAX_SINGLE_FILE_BYTES {
                continue;
            }
            let data = fs::read(&path)?;
            if should_skip_pad_push_file(&fname, &data) {
                continue;
            }
            if total_bytes.saturating_add(data.len()) > MAX_TOTAL_PUSH_BYTES {
                bail!("win_exec sync_to_pad exceeded 24 MiB safety cap; narrow workdir or sync_subpath.");
            }
            let rel = path
                .strip_prefix(base_pad_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let safe_rel = validate_safe_rel_path(&rel)?;
            if safe_rel.is_empty() {
                continue;
            }
            total_bytes += data.len();
            out.push((safe_rel, data));
        }
    }
    Ok((out, total_bytes))
}

pub async fn push_local_pad_dir_to_remote(
    tx: &PadTransport,
    base_pad_dir: &Path,
    scan_dir: &Path,
) -> Result<(usize, usize)> {
    let (entries, total_bytes) = collect_local_pad_push_entries(base_pad_dir, scan_dir)?;
    if entries.is_empty() {
        return Ok((0, 0));
    }
    let items: Vec<Value> = entries
        .iter()
        .map(|(rel, bytes)| {
            json!({
                "p": rel,
                "b": B64_STD.encode(bytes),
            })
        })
        .collect();
    let payload = serde_json::to_vec(&items)?;
    let unpack_cmd = r#"python3 -c '
import base64, json, os, sys
root = "/content/scratch/work"
os.makedirs(root, exist_ok=True)
items = json.loads(sys.stdin.buffer.read().decode("utf-8"))
for it in items:
    rel = os.path.normpath(it["p"]).lstrip("/")
    if rel.startswith("..") or "/../" in f"/{rel}/":
        raise RuntimeError(f"unsafe path: {rel}")
    dst = os.path.join(root, rel)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(dst, "wb") as f:
        f.write(base64.b64decode(it["b"]))
'"#;
    let res = tx
        .exec_bash_captured(unpack_cmd, Some(&payload), 60)
        .await?;
    if res.code != 0 {
        bail!("Remote unpack exited {}: {}", res.code, res.stderr.trim());
    }
    Ok((entries.len(), total_bytes))
}

#[allow(dead_code)]
pub async fn execute_win_tool(
    pad_transport: Option<&PadTransport>,
    workspace_root: &Path,
    raw_args: &str,
) -> (String, String) {
    execute_win_tool_with_timeout(
        pad_transport,
        workspace_root,
        raw_args,
        DEFAULT_WIN_EXEC_TIMEOUT_SECS,
    )
    .await
}

pub async fn execute_win_tool_with_timeout(
    pad_transport: Option<&PadTransport>,
    workspace_root: &Path,
    raw_args: &str,
    default_timeout_secs: u64,
) -> (String, String) {
    execute_win_tool_with_options(
        pad_transport,
        workspace_root,
        raw_args,
        default_timeout_secs,
        false,
    )
    .await
}

fn kill_windows_process_tree_by_pid(pid: Option<u32>) {
    #[cfg(windows)]
    if let Some(p) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &p.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

struct ChildTreeKillGuard {
    pid: Option<u32>,
    disarmed: bool,
}

impl Drop for ChildTreeKillGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            kill_windows_process_tree_by_pid(self.pid);
        }
    }
}

pub async fn execute_win_tool_with_options(
    pad_transport: Option<&PadTransport>,
    workspace_root: &Path,
    raw_args: &str,
    default_timeout_secs: u64,
    allow_workspace_root: bool,
) -> (String, String) {
    let (rep, sum, _) = execute_win_tool_detailed(
        pad_transport,
        workspace_root,
        raw_args,
        default_timeout_secs,
        allow_workspace_root,
    )
    .await;
    (rep, sum)
}

pub async fn execute_win_tool_detailed(
    pad_transport: Option<&PadTransport>,
    workspace_root: &Path,
    raw_args: &str,
    default_timeout_secs: u64,
    allow_workspace_root: bool,
) -> (String, String, Option<i32>) {
    let args: Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("Invalid JSON tool arguments: {e}");
            return (msg.clone(), msg, None);
        }
    };
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        let msg = "Missing required 'command' parameter for win_exec.".to_string();
        return (msg.clone(), msg, None);
    };
    let use_root = args.get("root").and_then(Value::as_bool).unwrap_or(false);
    if use_root && !allow_workspace_root {
        let msg = "win_exec root=true is disabled; enable Developer Mode workspace-root access via `/dev root on` or `colab dev win --root`.".to_string();
        return (msg.clone(), msg, None);
    }
    let sync_from_pad = args
        .get("sync_from_pad")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sync_to_pad = args
        .get("sync_to_pad")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let timeout_secs = clamp_tool_timeout_secs(
        args.get("timeout_secs").and_then(Value::as_u64),
        default_timeout_secs,
    );

    let scoped_sub = match args.get("sync_subpath").and_then(Value::as_str) {
        Some(raw_s) if !raw_s.trim().is_empty() => match validate_safe_rel_path(raw_s) {
            Ok(s) => Some(s),
            Err(e) => {
                let msg = format!("win_exec invalid sync_subpath: {e}");
                return (msg.clone(), msg, None);
            }
        },
        _ => None,
    };

    let mut sync_notes = Vec::new();
    if sync_from_pad {
        if let Some(tx) = pad_transport {
            let remote_filter = scoped_sub.as_deref().filter(|s| !s.is_empty());
            match pull_files_from_pad(tx, workspace_root, remote_filter, None).await {
                Ok((cnt, bytes, _)) => {
                    sync_notes.push(format!("pulled {cnt} file(s) ({bytes} B)"));
                }
                Err(e) => {
                    let msg = format!("win_exec sync_from_pad failed: {e}");
                    return (msg.clone(), msg, None);
                }
            }
        }
    }

    let base_pad_dir = workspace_root.join(LOCAL_PAD_DEFAULT_DIR);
    let exec_base = if use_root {
        workspace_root.to_path_buf()
    } else {
        base_pad_dir.clone()
    };
    let sub = match args.get("workdir").and_then(Value::as_str) {
        Some(w) => match validate_safe_rel_path(w) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("win_exec invalid workdir: {e}");
                return (msg.clone(), msg, None);
            }
        },
        None => String::new(),
    };
    let exec_dir = if sub.is_empty() {
        exec_base
    } else {
        exec_base.join(sub.replace('/', std::path::MAIN_SEPARATOR_STR))
    };
    if let Err(e) = fs::create_dir_all(&exec_dir) {
        let msg = format!("win_exec failed creating '{}': {e}", exec_dir.display());
        return (msg.clone(), msg, None);
    }

    let mut child_cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("powershell");
        c.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            command,
        ]);
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        c.creation_flags(CREATE_NEW_PROCESS_GROUP);
        c
    } else {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.args(["-c", command]);
        c
    };
    child_cmd
        .current_dir(&exec_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match child_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("win_exec spawn failed: {e}");
            return (msg.clone(), msg, None);
        }
    };

    let mut tree_guard = ChildTreeKillGuard {
        pid: child.id(),
        disarmed: false,
    };
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let read_out = async {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stdout_pipe {
            let _ = tokio::io::AsyncReadExt::read_to_end(s, &mut buf).await;
        }
        buf
    };
    let read_err = async {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stderr_pipe {
            let _ = tokio::io::AsyncReadExt::read_to_end(s, &mut buf).await;
        }
        buf
    };

    let timed_res = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        tokio::join!(child.wait(), read_out, read_err)
    })
    .await;

    match timed_res {
        Ok((Ok(status), stdout_bytes, stderr_bytes)) => {
            tree_guard.disarmed = true;
            let code = status.code().unwrap_or(1);
            let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
            let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();

            if sync_to_pad {
                if let Some(tx) = pad_transport {
                    let push_dir = match scoped_sub.as_deref() {
                        Some(s) if !s.is_empty() => {
                            base_pad_dir.join(s.replace('/', std::path::MAIN_SEPARATOR_STR))
                        }
                        _ if use_root => base_pad_dir.clone(),
                        _ => exec_dir.clone(),
                    };
                    match push_local_pad_dir_to_remote(tx, &base_pad_dir, &push_dir).await {
                        Ok((cnt, bytes)) => {
                            sync_notes.push(format!("pushed {cnt} file(s) ({bytes} B)"));
                        }
                        Err(e) => {
                            let msg = format!(
                                "win_exec sync_to_pad failed after command exit {code}: {e}"
                            );
                            return (msg.clone(), msg, None);
                        }
                    }
                }
            }

            let combined = if stderr.trim().is_empty() {
                stdout
            } else if stdout.trim().is_empty() {
                stderr
            } else {
                format!("STDOUT:\n{stdout}\n\nSTDERR:\n{stderr}")
            };
            let (trunc, _) =
                crate::browse::truncate_utf8_bytes(&combined, PAD_TOOL_MAX_OUTPUT_BYTES);
            let prefix = if sync_notes.is_empty() {
                String::new()
            } else {
                format!("{}, ", sync_notes.join(", "))
            };
            let summary = format!("{prefix}exit {code} ({} B)", trunc.len());
            let report = format!(
                "Host: local ({})\nSync: {}\nWorkdir: {}\nTimeout: {}s\nExit code: {code}\n{trunc}",
                std::env::consts::OS,
                if sync_notes.is_empty() {
                    "none".to_string()
                } else {
                    sync_notes.join(", ")
                },
                exec_dir.display(),
                timeout_secs
            );
            (report, summary, Some(code))
        }
        Ok((Err(e), _, _)) => {
            kill_windows_process_tree_by_pid(tree_guard.pid);
            tree_guard.disarmed = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
            let msg = format!("win_exec wait failed: {e}");
            (msg.clone(), msg, None)
        }
        Err(_) => {
            kill_windows_process_tree_by_pid(tree_guard.pid);
            tree_guard.disarmed = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
            let msg = format!("win_exec timed out after {timeout_secs}s.");
            (msg.clone(), msg, None)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_toolchain_and_package_specs_while_blocking_shell_injection() {
        let zig = ToolchainSpec::parse("zig@latest").unwrap();
        assert_eq!(zig.kind, ToolchainKind::Zig);
        assert_eq!(zig.to_ctl_arg(), "zig@latest");

        let rust_pin = ToolchainSpec::parse("rust@1.85.0").unwrap();
        assert_eq!(rust_pin.to_ctl_arg(), "rust@1.85.0");

        let c_zig = ToolchainSpec::parse("c").unwrap();
        assert_eq!(c_zig.to_ctl_arg(), "c@zig");

        assert!(ToolchainSpec::parse("zig@0.14.0;rm -rf /").is_err());
        assert!(ToolchainSpec::parse("rust@../bad").is_err());

        assert_eq!(
            PadPackageSpec::parse("@crate:rayon").unwrap(),
            PadPackageSpec::CargoAdd("rayon".into())
        );
        assert_eq!(
            PadPackageSpec::parse("binstall:ripgrep").unwrap(),
            PadPackageSpec::CargoBinstall("ripgrep".into())
        );
        assert_eq!(
            PadPackageSpec::parse("npm:@types/node@22").unwrap(),
            PadPackageSpec::NpmInstall("@types/node@22".into())
        );
        assert_eq!(
            PadPackageSpec::parse("pypi:httpx@0.27.2").unwrap(),
            PadPackageSpec::UvPipInstall("httpx==0.27.2".into())
        );
        let gh = PadPackageSpec::parse("gh:ggml-org/llama.cpp@b5000").unwrap();
        assert!(gh.to_shell_snippet().contains("--depth 1 --branch 'b5000'"));

        assert!(PadPackageSpec::parse("crate:bad;whoami").is_err());
        assert!(PadPackageSpec::parse("npm:--eval=evil").is_err());
        assert!(PadPackageSpec::parse("binstall:--root=/tmp").is_err());
        assert!(PadPackageSpec::parse("gh:owner/repo@--upload-pack=evil").is_err());
        assert!(ToolchainSpec::parse("rust@--help").is_err());
        assert_eq!(generate_pad_bridge_token().len(), 64);
        let utf8_pad_args = "æøå—".repeat(40);
        assert!(summarize_pad_tool_args(&utf8_pad_args).ends_with("..."));
        assert!(validate_safe_rel_path("../etc/passwd").is_err());
        assert!(validate_safe_rel_path("/abs/path").is_err());
        assert_eq!(
            validate_safe_rel_path("./sub\\main.zig").unwrap(),
            "sub/main.zig"
        );
    }

    #[test]
    fn parses_pad_repl_commands_and_builds_throttled_shell_commands() {
        assert!(PadReplCommand::parse("/paste").is_none());
        assert_eq!(
            PadReplCommand::parse("/pad").unwrap().unwrap(),
            PadReplCommand::Status
        );
        assert_eq!(
            PadReplCommand::parse("/pad auto on --save")
                .unwrap()
                .unwrap(),
            PadReplCommand::Auto {
                enable: Some(true),
                save: true,
            }
        );
        assert_eq!(
            PadReplCommand::parse("/pad init cuda gpu_bench")
                .unwrap()
                .unwrap(),
            PadReplCommand::Init {
                template: PadTemplate::Cuda,
                name: Some("gpu_bench".into()),
            }
        );

        let run_cmd = PadReplCommand::parse("/pad run --win --pull cargo build --release")
            .unwrap()
            .unwrap();
        assert_eq!(
            run_cmd,
            PadReplCommand::Run {
                command: "cargo build --release".into(),
                windows_target: true,
                auto_pull: true,
            }
        );

        let shell =
            build_pad_run_shell_cmd_for_arch("cargo build --release", Some("demo"), true, "x86_64")
                .unwrap();
        assert!(shell.contains("CARGO_BUILD_TARGET='x86_64-pc-windows-gnu'"));
        assert!(shell.contains("nice -n 10"));
        assert!(shell.contains("flock -s /content/scratch/.toolchains/.lock"));

        let arm_shell = build_pad_run_shell_cmd_for_arch(
            "cargo build --release",
            Some("demo"),
            true,
            "aarch64",
        )
        .unwrap();
        assert!(arm_shell.contains("CARGO_BUILD_TARGET='aarch64-pc-windows-gnullvm'"));
        assert!(arm_shell.contains("COLAB_PAD_ZIG_WIN_TARGET='aarch64-windows-gnu'"));
        assert_eq!(
            resolve_pad_windows_arch_from(Some("arm64"), "x86_64"),
            "aarch64"
        );
        assert_eq!(resolve_pad_windows_arch_from(None, "aarch64"), "aarch64");
        assert_eq!(resolve_pad_windows_arch_from(None, "x86_64"), "x86_64");

        let cuda_init = build_pad_init_shell_cmd(PadTemplate::Cuda, Some("ktest")).unwrap();
        assert!(cuda_init.contains("kernel.cu"));

        let warm = build_autowarm_shell_cmd();
        assert!(warm.contains("nohup flock -n /content/scratch/.toolchains/.lock nice -n 15"));

        let ctl = generate_remote_pad_ctl_script();
        assert!(!ctl.contains("__ZIG_IDX__"));
        assert!(ctl.contains("cargo-binstall"));
        assert!(ctl.contains("zig-cc-win"));
        assert!(ctl.contains("# pad-ctl-v8"));
        assert!(ctl.contains(":libsynchronization.a"));
    }

    #[test]
    fn local_sync_walker_skips_heavy_build_bloat_directories() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("target").join("debug")).unwrap();
        fs::create_dir_all(dir.path().join("node_modules").join("pkg")).unwrap();
        fs::create_dir_all(dir.path().join(".venv").join("lib")).unwrap();

        fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"demo\"").unwrap();
        fs::write(dir.path().join("src").join("main.rs"), "fn main() {}").unwrap();
        fs::write(
            dir.path().join("target").join("debug").join("huge.rlib"),
            "bloat",
        )
        .unwrap();
        fs::write(
            dir.path().join("node_modules").join("pkg").join("index.js"),
            "bloat",
        )
        .unwrap();
        fs::write(
            dir.path().join(".venv").join("lib").join("site.py"),
            "bloat",
        )
        .unwrap();

        let files = collect_local_sync_files(dir.path(), 1024 * 1024).unwrap();
        let rels: Vec<&str> = files.iter().map(|(r, _, _)| r.as_str()).collect();
        assert_eq!(rels, vec!["Cargo.toml", "src/main.rs"]);
    }

    #[test]
    fn bridge_transport_and_multiline_slash_split_work_offline() {
        let split = split_multiline_leading_slash_cmd(
            "/pad auto on\nWrite a standalone Zig CLI in src/fast_hash.zig",
        )
        .unwrap();
        assert_eq!(split.0, "/pad auto on");
        assert_eq!(split.1, "Write a standalone Zig CLI in src/fast_hash.zig");
        assert_eq!(
            expand_chat_command_batch("/update auto on; /update status"),
            vec!["/update auto on", "/update status"]
        );
        assert!(split_multiline_leading_slash_cmd("/system line1\nline2").is_none());
        let launch = build_remote_bridge_launch_cmd(9932, "abc123def");
        assert!(!launch.contains('"'));
        assert!(!launch.contains('='));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let srv_task = tokio::spawn(async move {
                for _ in 0..2 {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap();
                    let req = String::from_utf8_lossy(&buf[..n]);
                    assert!(req.contains("x-colab-pad-token: secret123") || req.contains("X-Colab-Pad-Token: secret123"));
                    let body = if req.starts_with("GET /health") {
                        json!({"status": "ok", "ready": true}).to_string()
                    } else {
                        json!({
                            "code": 0,
                            "stdout_b64": B64_STD.encode(b"0.17.1\n"),
                            "stderr_b64": ""
                        })
                        .to_string()
                    };
                    let pkt = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(pkt.as_bytes()).await.unwrap();
                }
            });

            let http = Client::builder().no_proxy().build().unwrap();
            let ep = format!("http://127.0.0.1:{port}");
            assert!(is_pad_bridge_healthy(&http, &ep, "secret123").await);

            let tx = PadTransport::Bridge {
                session_name: "coder-lab".into(),
                http,
                endpoint: ep,
                token: "secret123".into(),
            };
            let out = tx.exec_bash_captured("zig version", None, 10).await.unwrap();
            assert_eq!(out.code, 0);
            assert_eq!(out.stdout.trim(), "0.17.1");
            srv_task.await.unwrap();
        });
    }

    #[test]
    fn emoji_filter_and_local_win_exec_work_cleanly() {
        assert_eq!(validate_safe_rel_path(".").unwrap(), "");
        assert_eq!(validate_safe_rel_path("./").unwrap(), "");
        assert_eq!(validate_safe_rel_path("a/./b").unwrap(), "a/b");

        let check = char::from_u32(0x2705).unwrap();
        let rocket = char::from_u32(0x1F680).unwrap();
        let warn_sym = char::from_u32(0x26A0).unwrap();
        let vs16 = char::from_u32(0xFE0F).unwrap();

        let dirty = format!(
            "{check} Done — æøå ÆØÅ | box: ┌─┼─┐ | arrow: → | math: ≠ ≤ {warn_sym}{vs16} fast {rocket}"
        );
        let cleaned = strip_emojis(&dirty);
        assert!(!cleaned.contains(check));
        assert!(!cleaned.contains(rocket));
        assert!(!cleaned.contains(warn_sym));
        assert!(cleaned.starts_with("Done — æøå ÆØÅ"));
        assert!(cleaned.contains("┌─┼─┐"));
        assert!(cleaned.contains("→"));
        assert!(cleaned.contains("≠ ≤ fast"));

        let mut tf = EmojiStreamFilter::new();
        let mut cf = EmojiStreamFilter::new();
        let mut sse_only_emoji = json!({
            "choices": [{ "delta": { "content": check.to_string() } }]
        });
        filter_sse_chunk_emojis(&mut sse_only_emoji, &mut tf, &mut cf);
        assert!(sse_only_emoji["choices"][0]["delta"]["content"].is_null());

        let dir = tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (report, summary) = execute_win_tool(
                None,
                dir.path(),
                r#"{"command":"echo colab_win_ok","workdir":"."}"#,
            )
            .await;
            assert!(summary.contains("exit 0"), "unexpected summary: {summary}");
            assert!(
                report.contains("colab_win_ok"),
                "unexpected report: {report}"
            );
        });
    }

    #[test]
    fn ffi_win_shims_keepalive_creds_and_push_manifest_work_offline() {
        let ctl = generate_remote_pad_ctl_script();
        assert!(ctl.contains("# pad-ctl-v8"));
        assert!(ctl.contains("zig-cxx-win"));
        assert!(ctl.contains("is_no_link"));
        assert!(ctl.contains("resolve_user_archive"));
        assert!(ctl.contains("archive_needs_cxx"));
        assert!(ctl.contains("x86_64-w64-mingw32-g++"));
        assert!(ctl.contains("aarch64-w64-mingw32-g++"));

        let win_sh =
            build_pad_run_shell_cmd_for_arch("cargo build --release", Some("demo"), true, "x86_64")
                .unwrap();
        assert!(win_sh
            .contains("CXX_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-cxx-win'"));
        assert!(win_sh.contains(
            "RANLIB_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-ranlib'"
        ));

        let schema = win_tool_definitions();
        assert!(schema[0]["function"]["parameters"]["properties"]["sync_to_pad"].is_object());
        assert!(summarize_win_tool_args(
            r#"{"command":"dir","sync_from_pad":true,"sync_to_pad":true}"#
        )
        .contains("sync=pull+push"));

        update_live_session_creds(
            "coder-lab",
            "https://old.example",
            "https://new.example",
            "tok_v2",
        );
        assert_eq!(
            resolve_live_creds_for_url("https://old.example", "tok_v1"),
            ("https://new.example".to_string(), "tok_v2".to_string())
        );

        let tmp = tempdir().unwrap();
        let pad_dir = tmp.path().join(".colab").join("pad");
        fs::create_dir_all(pad_dir.join("sub").join("target")).unwrap();
        fs::write(pad_dir.join("sub").join("input.txt"), b"payload-123").unwrap();
        fs::write(pad_dir.join("sub").join("app.exe"), b"MZ\x90\x00").unwrap();
        fs::write(pad_dir.join("sub").join("linux_bin"), b"\x7fELF\x02\x01").unwrap();
        fs::write(
            pad_dir.join("sub").join("target").join("ignored.rs"),
            b"// skip",
        )
        .unwrap();

        let (entries, total) =
            collect_local_pad_push_entries(&pad_dir, &pad_dir.join("sub")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "sub/input.txt");
        assert_eq!(total, 11);
    }

    #[test]
    fn multi_command_chat_queue_and_win_repl_parse_cleanly() {
        // 1. Exact 3-line transcript paste that previously threw os error 123
        let batch =
            expand_chat_command_batch("/transcript torture-v052\n/clear\n/resume torture-v052");
        assert_eq!(
            batch,
            vec!["/transcript torture-v052", "/clear", "/resume torture-v052"]
        );

        // 2. Single-line `;` and `&&` chaining + preserving semicolons in prose & shell commands
        let inline = expand_chat_command_batch("/emoji on; Reply with rockets; keep it short");
        assert_eq!(
            inline,
            vec!["/emoji on", "Reply with rockets; keep it short"]
        );

        let chained = expand_chat_command_batch("/emoji off && /hops 20 && /win status");
        assert_eq!(chained, vec!["/emoji off", "/hops 20", "/win status"]);

        let shell_safe = expand_chat_command_batch(
            "/pad run cd rust_crc && cargo test; echo done ;; /win pull rust_crc",
        );
        assert_eq!(
            shell_safe,
            vec![
                "/pad run cd rust_crc && cargo test; echo done",
                "/win pull rust_crc"
            ]
        );

        // 3. Interleaved slash commands + multi-line prompts + fenced code & C `for (;;)` safety
        let interleaved = expand_chat_command_batch(
            "/emoji on\nLine 1\nLine 2\n/emoji off\nExplain `for (;;) { break; }`:\n```\n/clear\n/transcript nope\n```",
        );
        assert_eq!(interleaved.len(), 4);
        assert_eq!(interleaved[0], "/emoji on");
        assert_eq!(interleaved[1], "Line 1\nLine 2");
        assert_eq!(interleaved[2], "/emoji off");
        assert!(interleaved[3].contains("/clear\n/transcript nope"));

        // 4. WinReplCommand parser coverage
        assert_eq!(
            WinReplCommand::parse("/win status").unwrap().unwrap(),
            WinReplCommand::Status
        );
        assert_eq!(
            WinReplCommand::parse("/win timeout 300 --save")
                .unwrap()
                .unwrap(),
            WinReplCommand::Timeout {
                secs: Some(300),
                save: true
            }
        );
        assert_eq!(
            WinReplCommand::parse(
                "/win run --pull --root --workdir demo --timeout 90 .\\app.exe arg1"
            )
            .unwrap()
            .unwrap(),
            WinReplCommand::Run {
                pull_before: true,
                push_after: false,
                root_mode: true,
                workdir: Some("demo".to_string()),
                timeout_secs: Some(90),
                command: ".\\app.exe arg1".to_string(),
            }
        );
        assert_eq!(
            DevReplCommand::parse("/dev status").unwrap().unwrap(),
            DevReplCommand::Status
        );
        assert_eq!(
            DevReplCommand::parse("/dev root on --save")
                .unwrap()
                .unwrap(),
            DevReplCommand::Root {
                enable: Some(true),
                save: true,
            }
        );

        let dir = tempdir().unwrap();
        fs::write(dir.path().join("root_marker.txt"), "root_ok").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (blocked_rep, _) = execute_win_tool_with_options(
                None,
                dir.path(),
                r#"{"command":"echo test","root":true}"#,
                30,
                false,
            )
            .await;
            assert!(blocked_rep.contains("root=true is disabled"));

            let (ok_rep, ok_sum) = execute_win_tool_with_options(
                None,
                dir.path(),
                r#"{"command":"if (Test-Path root_marker.txt) { Write-Output 'ROOT_MARKER_FOUND' }","root":true}"#,
                30,
                true,
            )
            .await;
            assert!(ok_sum.contains("exit 0"), "unexpected summary: {ok_sum}");
            assert!(ok_rep.contains("ROOT_MARKER_FOUND"), "unexpected report: {ok_rep}");
        });
    }
}
