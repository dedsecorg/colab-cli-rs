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
                if ft.is_symlink() {
                    continue;
                }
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
    let (base, exists, total_files, total_bytes, binaries) =
        inspect_local_pad_sandbox(workspace_root);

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
        if exists { "yes" } else { "no" },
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

pub(super) fn kill_windows_process_tree_by_pid(pid: Option<u32>) {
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

pub(super) struct ChildTreeKillGuard {
    pub(super) pid: Option<u32>,
    pub(super) disarmed: bool,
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

const WIN_EXEC_PIPE_CAPTURE_CAP_BYTES: usize = 256 * 1024;

pub(super) async fn read_pipe_capped<R>(pipe: Option<R>, cap_bytes: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(mut reader) = pipe else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match tokio::io::AsyncReadExt::read(&mut reader, &mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let rem = cap_bytes.saturating_sub(kept.len());
                if rem > 0 {
                    kept.extend_from_slice(&chunk[..rem.min(n)]);
                }
            }
        }
    }
    kept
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
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let read_out = read_pipe_capped(stdout_pipe, WIN_EXEC_PIPE_CAPTURE_CAP_BYTES);
    let read_err = read_pipe_capped(stderr_pipe, WIN_EXEC_PIPE_CAPTURE_CAP_BYTES);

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
