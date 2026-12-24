#[allow(unused_imports)]
use anyhow::{anyhow, bail, Context, Result};
#[allow(unused_imports)]
use futures_util::StreamExt;
#[allow(unused_imports)]
use reqwest::Client;
#[allow(unused_imports)]
use rustyline::completion::{Completer, Pair};
#[allow(unused_imports)]
use rustyline::highlight::Highlighter;
#[allow(unused_imports)]
use rustyline::hint::Hinter;
#[allow(unused_imports)]
use rustyline::history::DefaultHistory;
#[allow(unused_imports)]
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
#[allow(unused_imports)]
use rustyline::{
    Cmd, ConditionalEventHandler, Editor, Event, EventContext, EventHandler, Helper, KeyCode,
    KeyEvent, Modifiers, Movement, RepeatCount,
};
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use std::collections::BTreeSet;
#[allow(unused_imports)]
use std::fs;
#[allow(unused_imports)]
use std::io::{self, IsTerminal, Write};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::process::Command;
#[allow(unused_imports)]
use std::sync::{Arc, Mutex};
#[allow(unused_imports)]
use std::time::{Duration, Instant};

use super::*;
#[allow(unused_imports)]
use crate::auth::AuthProvider;
#[allow(unused_imports)]
use crate::ssh::{self, PortForwardGuard};
#[allow(unused_imports)]
use crate::state::SessionState;

pub fn pick_or_bootstrap_session(
    sessions: &[SessionState],
    explicit: Option<&str>,
    workspace_root: &Path,
) -> Result<Option<String>> {
    if let Some(name) = explicit {
        return Ok(Some(name.to_string()));
    }

    if sessions.is_empty() {
        // Only offer to run a local native bootstrapper if one actually exists on disk;
        // otherwise skip quietly so public clones without local `.colab` setup stay completely clean.
        if io::stdin().is_terminal() {
            if let Some(setup_bin) = find_optional_bootstrap_bin(workspace_root) {
                eprintln!("[colab] No active Colab sessions found.");
                eprint!(
                    "[colab] Found '{}'. Run it now to provision a GPU LLM session? [y/N]: ",
                    setup_bin.display()
                );
                io::stderr().flush()?;
                let mut ans = String::new();
                io::stdin().read_line(&mut ans)?;
                let trimmed = ans.trim().to_ascii_lowercase();
                if trimmed == "y" || trimmed == "yes" {
                    eprint!("[colab] Session name [llm]: ");
                    io::stderr().flush()?;
                    let mut sname = String::new();
                    io::stdin().read_line(&mut sname)?;
                    let chosen = if sname.trim().is_empty() {
                        "llm".to_string()
                    } else {
                        sname.trim().to_string()
                    };

                    let cur_exe = std::env::current_exe()?;
                    let exe_dir = cur_exe
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| workspace_root.to_path_buf());
                    let cur_path = std::env::var("PATH").unwrap_or_default();
                    let path_sep = if cfg!(windows) { ";" } else { ":" };
                    let merged_path = format!("{}{path_sep}{cur_path}", exe_dir.display());

                    let status = Command::new(&setup_bin)
                        .args(["--session", &chosen])
                        .env("COLAB_EXE", &cur_exe)
                        .env("PATH", merged_path)
                        .status()
                        .with_context(|| {
                            format!(
                                "Failed to launch bootstrap binary '{}'",
                                setup_bin.display()
                            )
                        })?;

                    if !status.success() {
                        bail!("Bootstrap binary exited with status {}", status);
                    }
                    return Ok(Some(chosen));
                }
            }
        }
        return Ok(None);
    }

    if sessions.len() == 1 || !io::stdin().is_terminal() {
        eprintln!("[colab] Using active session '{}'.", sessions[0].name);
        return Ok(Some(sessions[0].name.clone()));
    }

    eprintln!("\nActive Colab Sessions:");
    for (idx, s) in sessions.iter().enumerate() {
        eprintln!("  [{}] {}", idx + 1, s.name);
    }
    loop {
        eprint!("Select session [1-{}] (Enter for 1): ", sessions.len());
        io::stderr().flush()?;
        let mut line = String::new();
        let n = io::stdin().read_line(&mut line)?;
        if n == 0 {
            bail!("Aborted session selection.");
        }
        let t = line.trim();
        if t.is_empty() {
            return Ok(Some(sessions[0].name.clone()));
        }
        if let Ok(choice) = t.parse::<usize>() {
            if (1..=sessions.len()).contains(&choice) {
                return Ok(Some(sessions[choice - 1].name.clone()));
            }
        }
        if let Some(found) = sessions.iter().find(|s| s.name.eq_ignore_ascii_case(t)) {
            return Ok(Some(found.name.clone()));
        }
        eprintln!("Invalid choice '{}'. Enter a number or session name.", t);
    }
}

pub(super) async fn is_endpoint_healthy(http: &Client, base_url: &str) -> bool {
    for suffix in ["/health", "/v1/models"] {
        let url = format!("{base_url}{suffix}");
        if let Ok(resp) = http
            .get(&url)
            .timeout(Duration::from_millis(1500))
            .send()
            .await
        {
            if resp.status().is_success() {
                return true;
            }
        }
    }
    false
}

pub(super) fn read_explicit_paste_block(
    rl: &mut Editor<ChatHelper, DefaultHistory>,
    initial: Option<&str>,
) -> Result<Option<String>> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(first) = initial {
        lines.push(first.to_string());
    }
    eprintln!(
        "[colab] Explicit paste mode — finish with /end (or Ctrl-D) on its own line, /cancel or Ctrl-C to abort."
    );
    loop {
        match rl.readline("... ") {
            Ok(line) => {
                let trimmed = line.trim();
                if trimmed == "/cancel" {
                    eprintln!("[colab] Paste cancelled.");
                    return Ok(None);
                }
                if trimmed == "/end" {
                    break;
                }
                lines.push(line);
            }
            Err(rustyline::error::ReadlineError::Interrupted) => {
                eprintln!("^C [colab] Paste cancelled.");
                return Ok(None);
            }
            Err(rustyline::error::ReadlineError::Eof) => break,
            Err(e) => bail!("Readline error during paste: {e}"),
        }
    }
    let joined = lines.join("\n");
    if joined.trim().is_empty() {
        eprintln!("[colab] Empty paste block ignored.");
        return Ok(None);
    }
    Ok(Some(joined))
}

pub(super) fn handle_copy_command(arg: &str, shared: &Arc<Mutex<SharedClipboardState>>) {
    let Ok(st) = shared.lock() else {
        return;
    };
    let mode = arg.trim().to_ascii_lowercase();
    match mode.as_str() {
        "" | "code" => {
            let Some(ref reply) = st.last_model_reply else {
                eprintln!("[colab] No model reply available to copy yet.");
                return;
            };
            if let Some(code) = extract_last_fenced_code_block(reply) {
                match copy_to_os_clipboard(&code) {
                    Ok(()) => eprintln!(
                        "[colab] Copied last fenced code block ({} chars) to clipboard.",
                        code.len()
                    ),
                    Err(e) => eprintln!("[colab] {e}"),
                }
            } else if mode == "code" {
                eprintln!("[colab] No fenced code block found in the last reply (use `/copy reply` for full text).");
            } else {
                match copy_to_os_clipboard(reply) {
                    Ok(()) => eprintln!(
                        "[colab] No code fence in last reply — copied full reply ({} chars) to clipboard.",
                        reply.len()
                    ),
                    Err(e) => eprintln!("[colab] {e}"),
                }
            }
        }
        "reply" | "last" => {
            let Some(ref reply) = st.last_model_reply else {
                eprintln!("[colab] No model reply available to copy yet.");
                return;
            };
            match copy_to_os_clipboard(reply) {
                Ok(()) => eprintln!(
                    "[colab] Copied full last model reply ({} chars) to clipboard.",
                    reply.len()
                ),
                Err(e) => eprintln!("[colab] {e}"),
            }
        }
        "prompt" => {
            let Some(ref p) = st.last_user_prompt else {
                eprintln!("[colab] No sent prompt in history yet.");
                return;
            };
            match copy_to_os_clipboard(p) {
                Ok(()) => eprintln!(
                    "[colab] Copied last user prompt ({} chars) to clipboard.",
                    p.len()
                ),
                Err(e) => eprintln!("[colab] {e}"),
            }
        }
        "all" | "history" => {
            let full = st.format_full_transcript();
            if full.is_empty() {
                eprintln!("[colab] Chat transcript is empty.");
                return;
            }
            match copy_to_os_clipboard(&full) {
                Ok(()) => eprintln!(
                    "[colab] Copied full chat transcript ({} turns, {} chars) to clipboard.",
                    st.transcript.len(),
                    full.len()
                ),
                Err(e) => eprintln!("[colab] {e}"),
            }
        }
        _ => {
            eprintln!("[colab] Usage: /copy [code | reply | prompt | all]");
        }
    }
}

pub(super) fn handle_save_command(
    raw_arg: &str,
    workspace_root: &Path,
    shared: &Arc<Mutex<SharedClipboardState>>,
) {
    let trimmed = raw_arg.trim();
    if trimmed.is_empty() {
        eprintln!("[colab] Usage: /save <path> (writes last fenced code block, or `/save --full <path>` for full reply)");
        return;
    }
    let (force_full, path_part) = if let Some(rest) = trimmed.strip_prefix("--full ") {
        (true, rest.trim().trim_matches('"'))
    } else {
        (false, trimmed.trim_matches('"'))
    };

    let reply = {
        let Ok(st) = shared.lock() else {
            return;
        };
        match st.last_model_reply.clone() {
            Some(r) => r,
            None => {
                eprintln!("[colab] No model reply available to save yet.");
                return;
            }
        }
    };

    let (payload, kind) = if !force_full {
        if let Some(code) = extract_last_fenced_code_block(&reply) {
            (code, "fenced code block")
        } else {
            (reply, "full reply (no code fence found)")
        }
    } else {
        (reply, "full reply")
    };

    let dst = {
        let p = PathBuf::from(path_part);
        if p.is_absolute() {
            p
        } else {
            workspace_root.join(p)
        }
    };

    if let Some(parent) = dst.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!(
                "[colab] Could not create directory '{}': {e}",
                parent.display()
            );
            return;
        }
    }
    match fs::write(&dst, &payload) {
        Ok(()) => eprintln!(
            "[colab] Saved {} ({} bytes) -> {}",
            kind,
            payload.len(),
            dst.display()
        ),
        Err(e) => eprintln!("[colab] Failed writing '{}': {e}", dst.display()),
    }
}

#[allow(dead_code)]
pub(super) enum ActiveTunnelGuard {
    Legacy(PortForwardGuard),
    Multiplexed(ssh::MultiplexedTunnelGuard),
}

impl ActiveTunnelGuard {
    pub(super) fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Legacy(g) => g.try_wait(),
            Self::Multiplexed(g) => g.try_wait(),
        }
    }
}

pub(super) fn spawn_chat_tunnel_guard(
    proxy_cmd: &str,
    identity: Option<&str>,
    local_llm_port: u16,
    remote_llm_port: u16,
    local_pad_port: Option<u16>,
) -> Result<ActiveTunnelGuard> {
    if let Some(lpp) = local_pad_port {
        Ok(ActiveTunnelGuard::Multiplexed(
            ssh::spawn_multiplexed_tunnel_ssh(
                proxy_cmd,
                identity,
                local_llm_port,
                remote_llm_port,
                lpp,
                crate::pad::REMOTE_PAD_BRIDGE_PORT,
                "",
            )?,
        ))
    } else {
        Ok(ActiveTunnelGuard::Legacy(ssh::spawn_port_forward_ssh(
            proxy_cmd,
            identity,
            local_llm_port,
            remote_llm_port,
        )?))
    }
}

pub(super) struct BridgeCleanupGuard(pub(super) Option<String>);

impl Drop for BridgeCleanupGuard {
    fn drop(&mut self) {
        if let Some(ref s) = self.0 {
            crate::pad::clear_local_pad_bridge_tunnel_endpoint(s);
        }
    }
}
