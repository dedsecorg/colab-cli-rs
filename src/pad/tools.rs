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
