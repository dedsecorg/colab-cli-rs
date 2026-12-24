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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadTransportPreference {
    Auto,
    Bridge,
    Ssh,
    Kernel,
}

impl PadTransportPreference {
    pub fn parse_value(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("bridge" | "mux" | "mux-bridge" | "direct") => Self::Bridge,
            Some("ssh") => Self::Ssh,
            Some("kernel") => Self::Kernel,
            _ => Self::Auto,
        }
    }

    pub fn from_env() -> Self {
        let val = std::env::var("COLAB_PAD_TRANSPORT").ok();
        Self::parse_value(val.as_deref())
    }
}

#[derive(Debug, Clone)]
pub struct PadKernelParams {
    pub http: Client,
    pub url: String,
    pub token: String,
    pub kernel_id: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub session_id: Option<String>,
    pub persist_session_name: Option<String>,
    pub state_path_override: Option<PathBuf>,
    pub kernel_ctl_seeded: std::sync::Arc<AtomicBool>,
}

impl PadKernelParams {
    pub fn for_scratchpad(http: Client, session_name: &str, url: &str, token: &str) -> Self {
        let state_path = bridge_state_file_path(session_name);
        Self::build_for_scratchpad(http, session_name, url, token, state_path, false)
    }

    pub fn for_scratchpad_at_path(
        http: Client,
        session_name: &str,
        url: &str,
        token: &str,
        state_path: PathBuf,
    ) -> Self {
        Self::build_for_scratchpad(http, session_name, url, token, Some(state_path), true)
    }

    fn build_for_scratchpad(
        http: Client,
        session_name: &str,
        url: &str,
        token: &str,
        state_path: Option<PathBuf>,
        is_override: bool,
    ) -> Self {
        let prepared = match state_path.as_deref() {
            Some(p) => load_or_prepare_pad_bridge_state_at(p, session_name, url),
            None => PadBridgeLocalState::default(),
        };
        let ctl_seeded = prepared.pad_kernel_id.is_some()
            && prepared.ctl_rev.as_deref() == Some(CURRENT_PAD_CTL_REV);
        let pad_sid = prepared
            .pad_session_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        Self {
            http,
            url: url.to_string(),
            token: token.to_string(),
            kernel_id: std::sync::Arc::new(std::sync::Mutex::new(prepared.pad_kernel_id)),
            session_id: Some(pad_sid),
            persist_session_name: Some(session_name.to_string()),
            state_path_override: if is_override { state_path } else { None },
            kernel_ctl_seeded: std::sync::Arc::new(AtomicBool::new(ctl_seeded)),
        }
    }

    pub fn resolved_state_path(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.state_path_override {
            return Some(p.clone());
        }
        self.persist_session_name
            .as_deref()
            .and_then(bridge_state_file_path)
    }

    pub fn persist_kernel_state(
        &self,
        runtime_url: &str,
        kernel_id: Option<&str>,
        session_id: Option<&str>,
        ctl_rev: Option<&str>,
    ) {
        let Some(ref sname) = self.persist_session_name else {
            return;
        };
        let Some(path) = self.resolved_state_path() else {
            return;
        };
        persist_pad_kernel_state_at(&path, sname, runtime_url, kernel_id, session_id, ctl_rev);
    }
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
    },
    Kernel {
        session_name: String,
        params: PadKernelParams,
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

pub(super) fn cached_kernel_ctl_seed_prelude() -> &'static str {
    static PRELUDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PRELUDE.get_or_init(|| {
        let ctl_b64 = B64_STD.encode(generate_remote_pad_ctl_script().as_bytes());
        format!(
            r#"import base64 as _b64, os as _os
_COLAB_PAD_CTL_BYTES = _b64.b64decode('{ctl_b64}')
_ctl_dst = '{REMOTE_PAD_SCRIPT}'
_need_ctl_write = not _os.path.isfile(_ctl_dst)
if not _need_ctl_write:
    try:
        with open(_ctl_dst, 'rb') as _cf:
            _need_ctl_write = (_cf.read() != _COLAB_PAD_CTL_BYTES)
    except OSError:
        _need_ctl_write = True
if _need_ctl_write:
    _os.makedirs('{REMOTE_PAD_TC}', exist_ok=True)
    _os.makedirs('{REMOTE_PAD_WORK}', exist_ok=True)
    _ctl_tmp = f'{{_ctl_dst}}.tmp.{{_os.getpid()}}'
    with open(_ctl_tmp, 'wb') as _tf:
        _tf.write(_COLAB_PAD_CTL_BYTES)
    _os.chmod(_ctl_tmp, 0o700)
    _os.replace(_ctl_tmp, _ctl_dst)"#
        )
    })
}

pub(super) fn build_kernel_exec_python_code(
    bash_cmd: &str,
    stdin_bytes: Option<&[u8]>,
    timeout_secs: u64,
) -> String {
    let cmd_b64 = B64_STD.encode(bash_cmd.as_bytes());
    let in_b64 = B64_STD.encode(stdin_bytes.unwrap_or(&[]));
    format!(
        r#"import base64, json, os, signal, subprocess
_ctl_dst = '{REMOTE_PAD_SCRIPT}'
if '_COLAB_PAD_CTL_BYTES' in globals() and not os.path.isfile(_ctl_dst):
    os.makedirs('{REMOTE_PAD_TC}', exist_ok=True)
    os.makedirs('{REMOTE_PAD_WORK}', exist_ok=True)
    _ctl_tmp = f'{{_ctl_dst}}.tmp.{{os.getpid()}}'
    with open(_ctl_tmp, 'wb') as _tf:
        _tf.write(_COLAB_PAD_CTL_BYTES)
    os.chmod(_ctl_tmp, 0o700)
    os.replace(_ctl_tmp, _ctl_dst)
_cmd = base64.b64decode('{cmd_b64}').decode('utf-8')
_inp = base64.b64decode('{in_b64}') if '{in_b64}' else None
_p = subprocess.Popen(
    ['/bin/bash', '-c', _cmd],
    stdin=subprocess.PIPE if _inp is not None else subprocess.DEVNULL,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    start_new_session=True,
)
try:
    _out_b, _err_b = _p.communicate(input=_inp, timeout={timeout_secs})
    _code = _p.returncode
except subprocess.TimeoutExpired:
    try:
        os.killpg(_p.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    _out_b, _err_b = _p.communicate()
    _code = 124
    _out_b = _out_b or b''
    _err_b = (_err_b or b'') + b'\nCommand timed out after {timeout_secs}s'
except BaseException:
    try:
        os.killpg(_p.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        _p.wait(timeout=1.0)
    except Exception:
        pass
    raise
_res = json.dumps({{'code': _code, 'stdout': _out_b.decode('utf-8', 'replace'), 'stderr': _err_b.decode('utf-8', 'replace')}})
print('__COLAB_PAD_B64__:' + base64.b64encode(_res.encode('utf-8')).decode('ascii') + ':__END_PAD_B64__')
"#
    )
}

async fn exec_via_kernel_params(
    params: &PadKernelParams,
    bash_cmd: &str,
    stdin_bytes: Option<&[u8]>,
    timeout_secs: u64,
) -> Result<ExecOutput> {
    let py = build_kernel_exec_python_code(bash_cmd, stdin_bytes, timeout_secs);
    let http_cl = params.http.clone();
    let (url_cl, tok_cl) = resolve_live_creds_for_url(&params.url, &params.token);
    let prev_kid = params.kernel_id.lock().ok().and_then(|g| g.clone());
    let sid_cl = params.session_id.clone();
    let t_budget = timeout_secs as f64 + 15.0;
    let mut rt = ColabRuntime::new(http_cl, &url_cl, &tok_cl, prev_kid.clone(), sid_cl);

    let already_seeded = prev_kid.is_some() && params.kernel_ctl_seeded.load(Ordering::Relaxed);
    let seed_prelude = cached_kernel_ctl_seed_prelude();
    let (cold_pre, effective_py): (Option<&str>, std::borrow::Cow<'_, str>) = if already_seeded {
        (Some(seed_prelude), std::borrow::Cow::Borrowed(&py))
    } else {
        (
            None,
            std::borrow::Cow::Owned(format!("{seed_prelude}\n{py}")),
        )
    };

    let msgs = match rt
        .execute_code_with_cold_prelude(cold_pre, &effective_py, false, Some(t_budget), None, None)
        .await
    {
        Ok(m) => m,
        Err(e) => {
            if rt.kernel_id != prev_kid {
                params.kernel_ctl_seeded.store(false, Ordering::Relaxed);
                if let Ok(mut guard) = params.kernel_id.lock() {
                    *guard = rt.kernel_id.clone();
                }
                params.persist_kernel_state(
                    &url_cl,
                    rt.kernel_id.as_deref(),
                    Some(&rt.session_id),
                    None,
                );
            }
            return Err(e);
        }
    };
    let active_kid = rt.kernel_id.clone();
    let active_sid = rt.session_id.clone();
    let now_seeded = active_kid.is_some();
    params
        .kernel_ctl_seeded
        .store(now_seeded, Ordering::Relaxed);
    if let Ok(mut guard) = params.kernel_id.lock() {
        *guard = active_kid.clone();
    }
    if !already_seeded || prev_kid != active_kid {
        params.persist_kernel_state(
            &url_cl,
            active_kid.as_deref(),
            Some(&active_sid),
            now_seeded.then_some(CURRENT_PAD_CTL_REV),
        );
    }

    let mut stdout_stream = String::new();
    let mut kernel_err = None;
    for m in &msgs {
        match m.get("output_type").and_then(Value::as_str) {
            Some("stream") => {
                if let Some(t) = m.get("text").and_then(Value::as_str) {
                    stdout_stream.push_str(t);
                }
            }
            Some("error") => {
                let ename = m.get("ename").and_then(Value::as_str).unwrap_or("Error");
                let evalue = m.get("evalue").and_then(Value::as_str).unwrap_or("");
                kernel_err = Some(format!("{ename}: {evalue}"));
            }
            _ => {}
        }
    }
    let marker_start = "__COLAB_PAD_B64__:";
    let marker_end = ":__END_PAD_B64__";
    let Some(s_idx) = stdout_stream.find(marker_start) else {
        if let Some(err) = kernel_err {
            bail!("Scratchpad kernel execution failed ({err})");
        }
        bail!("Scratchpad kernel execution did not return completion status.");
    };
    let after = &stdout_stream[s_idx + marker_start.len()..];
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

pub const SSH_PGID_SUPERVISOR_PY: &str = r#"import base64, os, select, signal, subprocess, sys, time

cmd = base64.b64decode(sys.argv[2]).decode("utf-8")
timeout = float(sys.argv[3])
signal.signal(signal.SIGPIPE, signal.SIG_IGN)

p = subprocess.Popen(
    ["/bin/bash", "-c", cmd],
    stdin=None,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    start_new_session=True,
)

def kill_pg():
    try:
        os.killpg(p.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass

def on_sig(signum, _frame):
    kill_pg()
    sys.exit(128 + signum)

for _sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
    signal.signal(_sig, on_sig)

out_fd = p.stdout.fileno()
err_fd = p.stderr.fileno()
os.set_blocking(out_fd, False)
os.set_blocking(err_fd, False)

poller = select.poll()
poller.register(out_fd, select.POLLIN | select.POLLHUP)
poller.register(err_fd, select.POLLIN | select.POLLHUP)
poller.register(1, 0)
poller.register(2, 0)
open_pipes = 2
deadline = time.monotonic() + timeout
timed_out = False

def write_all(fd, data):
    mv = memoryview(data)
    off = 0
    while off < len(mv):
        try:
            n = os.write(fd, mv[off:])
            if n <= 0:
                return False
            off += n
        except BlockingIOError:
            time.sleep(0.005)
        except OSError:
            return False
    return True

def drain_nonblocking(src_fd, dst_fd):
    while True:
        try:
            chunk = os.read(src_fd, 32768)
        except BlockingIOError:
            return True, False
        except OSError:
            return True, True
        if not chunk:
            return True, True
        if not write_all(dst_fd, chunk):
            return False, False

while open_pipes > 0:
    rem = deadline - time.monotonic()
    if rem <= 0:
        timed_out = True
        kill_pg()
        break
    try:
        events = poller.poll(max(1, int(rem * 1000)))
    except InterruptedError:
        continue
    if not events:
        continue
    client_gone = False
    for fd, ev in events:
        if fd in (1, 2):
            if ev & (select.POLLERR | select.POLLHUP | select.POLLNVAL):
                client_gone = True
                break
            continue
        target = 1 if fd == out_fd else 2
        if ev & select.POLLIN:
            ok, eof = drain_nonblocking(fd, target)
            if not ok:
                client_gone = True
                break
            if eof:
                poller.unregister(fd)
                open_pipes -= 1
        elif ev & (select.POLLHUP | select.POLLERR | select.POLLNVAL):
            ok, _ = drain_nonblocking(fd, target)
            if not ok:
                client_gone = True
                break
            poller.unregister(fd)
            open_pipes -= 1
    if client_gone:
        kill_pg()
        try:
            p.wait(timeout=1.0)
        except Exception:
            pass
        sys.exit(141)

if timed_out:
    try:
        p.wait(timeout=2.0)
    except Exception:
        pass
    drain_nonblocking(out_fd, 1)
    drain_nonblocking(err_fd, 2)
    t_disp = int(timeout) if timeout.is_integer() else timeout
    write_all(2, f"\nCommand timed out after {t_disp}s\n".encode("utf-8"))
    sys.exit(124)

rc = p.wait()
sys.exit(rc if rc >= 0 else 128 - rc)
"#;

pub fn build_supervised_ssh_remote_cmd(bash_cmd: &str, timeout_secs: u64) -> String {
    let sup_b64 = B64_STD.encode(SSH_PGID_SUPERVISOR_PY.as_bytes());
    let cmd_b64 = B64_STD.encode(bash_cmd.as_bytes());
    format!(
        "exec python3 -u -c 'import base64,sys;exec(base64.b64decode(sys.argv[1]))' {sup_b64} {cmd_b64} {timeout_secs}"
    )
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
                if !is_local_loopback_bridge_endpoint(endpoint) {
                    bail!("Refusing non-loopback scratchpad bridge endpoint");
                }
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
                ..
            } => {
                let supervised_cmd = build_supervised_ssh_remote_cmd(bash_cmd, timeout_secs);
                let mut cmd = crate::ssh::make_ssh_tokio_command(
                    proxy_cmd,
                    identity.as_deref(),
                    &supervised_cmd,
                );
                if stdin_bytes.is_some() {
                    cmd.stdin(Stdio::piped());
                } else {
                    cmd.stdin(Stdio::null());
                }
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

                let mut child = cmd
                    .spawn()
                    .context("Failed launching OpenSSH client for scratchpad")?;
                let mut tree_guard = ChildTreeKillGuard {
                    pid: child.id(),
                    disarmed: false,
                };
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
                let outer_timeout = timeout_secs.saturating_add(12);
                let wait_res = tokio::time::timeout(
                    Duration::from_secs(outer_timeout),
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
                tree_guard.disarmed = true;
                if let Some(t) = stdin_task {
                    let _ = t.await;
                }

                let code = out.status.code().unwrap_or(1);
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();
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
                ..
            } => {
                let supervised_cmd = build_supervised_ssh_remote_cmd(bash_cmd, timeout_secs);
                let mut cmd = crate::ssh::make_ssh_tokio_command(
                    proxy_cmd,
                    identity.as_deref(),
                    &supervised_cmd,
                );
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = cmd
                    .spawn()
                    .context("Failed launching OpenSSH client for scratchpad")?;
                let mut tree_guard = ChildTreeKillGuard {
                    pid: child.id(),
                    disarmed: false,
                };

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

                let outer_timeout = timeout_secs.saturating_add(12);
                let status =
                    match tokio::time::timeout(Duration::from_secs(outer_timeout), child.wait())
                        .await
                    {
                        Ok(res) => {
                            let st = res?;
                            tree_guard.disarmed = true;
                            st
                        }
                        Err(_) => {
                            kill_windows_process_tree_by_pid(tree_guard.pid);
                            tree_guard.disarmed = true;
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
