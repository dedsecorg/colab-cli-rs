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

pub(super) struct ReplSlashCtx<'a> {
    pub(super) rl: &'a mut Editor<ChatHelper, DefaultHistory>,
    pub(super) http: &'a Client,
    pub(super) workspace_root: &'a Path,
    pub(super) config_override: Option<&'a Path>,
    pub(super) session_name: Option<&'a str>,
    pub(super) pad_kernel: &'a Option<crate::pad::PadKernelParams>,
    pub(super) active_preset_dir: &'a Option<PathBuf>,
    pub(super) pinned_block: &'a str,
    pub(super) pinned_files: usize,
    pub(super) pinned_bytes: usize,
    pub(super) attach_budget: usize,
    pub(super) shared_clip: &'a Arc<Mutex<SharedClipboardState>>,
    pub(super) pending_pasted_lines: &'a mut std::collections::VecDeque<String>,
    pub(super) history: &'a mut Vec<ChatMessage>,
    pub(super) ctx_stats: &'a mut ContextStats,
    pub(super) pending_attachment: &'a mut String,
    pub(super) configured_tool_hops: &'a mut usize,
    pub(super) emoji_enabled: &'a mut bool,
    pub(super) win_exec_enabled: &'a mut bool,
    pub(super) win_timeout_secs: &'a mut u64,
    pub(super) dev_mode_enabled: &'a mut bool,
    pub(super) dev_root_enabled: &'a mut bool,
    pub(super) pad_auto_enabled: &'a mut bool,
    pub(super) active_pad_transport: &'a mut Option<crate::pad::PadTransport>,
    pub(super) thinking_mode: &'a mut ThinkingMode,
    pub(super) user_system_override: &'a mut Option<String>,
    pub(super) _tunnel_guard: &'a mut Option<ActiveTunnelGuard>,
    pub(super) active_local_pad_port: &'a mut Option<u16>,
    pub(super) using_custom_endpoint: &'a mut bool,
    pub(super) active_base_url: &'a mut String,
    pub(super) server_max_ctx: &'a mut Option<u64>,
    pub(super) backend_offline: &'a mut bool,
    pub(super) last_failed_user_msg: &'a mut Option<String>,
}

pub(super) async fn try_handle_repl_slash_command(trimmed: &str, ctx: ReplSlashCtx<'_>) -> bool {
    let ReplSlashCtx {
        rl,
        http,
        workspace_root,
        config_override,
        session_name,
        pad_kernel,
        active_preset_dir,
        pinned_block,
        pinned_files,
        pinned_bytes,
        attach_budget,
        shared_clip,
        pending_pasted_lines,
        history,
        ctx_stats,
        pending_attachment,
        configured_tool_hops,
        emoji_enabled,
        win_exec_enabled,
        win_timeout_secs,
        dev_mode_enabled,
        dev_root_enabled,
        pad_auto_enabled,
        active_pad_transport,
        thinking_mode,
        user_system_override,
        _tunnel_guard,
        active_local_pad_port,
        using_custom_endpoint,
        active_base_url,
        server_max_ctx,
        backend_offline,
        last_failed_user_msg,
    } = ctx;

    if trimmed.eq_ignore_ascii_case("/hops") || trimmed.starts_with("/hops ") {
        let tail = trimmed
            .split_once(char::is_whitespace)
            .map(|(_, t)| t.trim())
            .unwrap_or("");
        match parse_hops_slash_args(tail) {
            Err(e) => eprintln!("[colab] {e}"),
            Ok((None, false)) => {
                eprintln!(
            "[colab] Autonomous tool-hop limit: {} (use `/hops unlimited` or `/hops <N> [--save]`).",
            format_tool_hops_label(*configured_tool_hops)
        );
            }
            Ok((maybe_val, save)) => {
                if let Some(v) = maybe_val {
                    *configured_tool_hops = v;
                    if let Ok(mut st) = shared_clip.lock() {
                        st.configured_tool_hops = *configured_tool_hops;
                    }
                }
                let label = format_tool_hops_label(*configured_tool_hops);
                if save {
                    match save_tool_hops_setting(*configured_tool_hops) {
                        Ok(p) => eprintln!(
                            "[colab] Autonomous tool-hop limit -> '{label}' (saved to {}).",
                            p.display()
                        ),
                        Err(e) => {
                            eprintln!("[colab] Failed saving tool-hop setting: {e}")
                        }
                    }
                } else {
                    eprintln!(
                "[colab] Autonomous tool-hop limit -> '{label}' for this session (append `--save` to persist)."
            );
                }
            }
        }
        return true;
    }

    if trimmed.eq_ignore_ascii_case("/emoji")
        || trimmed.eq_ignore_ascii_case("/emojis")
        || trimmed.starts_with("/emoji ")
        || trimmed.starts_with("/emojis ")
    {
        let tail = trimmed
            .split_once(char::is_whitespace)
            .map(|(_, t)| t.trim())
            .unwrap_or("");
        match parse_toggle_slash_args(tail, "/emoji [on|off] [--save]") {
            Err(e) => eprintln!("[colab] {e}"),
            Ok((enable, save)) => {
                *emoji_enabled = enable.unwrap_or(!*emoji_enabled);
                if let Ok(mut st) = shared_clip.lock() {
                    st.emoji_enabled = *emoji_enabled;
                }
                let desc = if *emoji_enabled {
                    "on (emojis allowed)"
                } else {
                    "off (all emojis filtered)"
                };
                if save {
                    match save_emoji_setting(*emoji_enabled) {
                        Ok(p) => eprintln!(
                            "[colab] Emoji output -> '{desc}' (saved to {}).",
                            p.display()
                        ),
                        Err(e) => eprintln!("[colab] Failed saving emoji setting: {e}"),
                    }
                } else {
                    eprintln!("[colab] Emoji output -> '{desc}' for this session (append `--save` to persist).");
                }
            }
        }
        return true;
    }

    if trimmed.eq_ignore_ascii_case("/help") || trimmed == "/?" {
        eprintln!("{}", format_chat_help_overview());
        return true;
    }

    if let Some(win_parsed) = crate::pad::WinReplCommand::parse(trimmed) {
        match win_parsed {
            Err(e) => {
                eprintln!("[win] {e}");
                pending_pasted_lines.clear();
            }
            Ok(crate::pad::WinReplCommand::Help) => {
                eprintln!("{}", crate::pad::format_win_help());
            }
            Ok(crate::pad::WinReplCommand::Status) => {
                eprintln!(
                    "{}",
                    crate::pad::format_local_win_status(
                        workspace_root,
                        *win_exec_enabled,
                        *win_timeout_secs
                    )
                );
            }
            Ok(crate::pad::WinReplCommand::Toggle { enable, save }) => {
                *win_exec_enabled = enable.unwrap_or(!*win_exec_enabled);
                if let Ok(mut st) = shared_clip.lock() {
                    st.win_exec_enabled = *win_exec_enabled;
                }
                if save {
                    match save_win_exec_setting(*win_exec_enabled) {
                        Ok(p) => eprintln!(
                    "[win] Autonomous local Windows execution (.colab/pad) -> '{}' (saved to {}).",
                    if *win_exec_enabled { "on" } else { "off" },
                    p.display()
                ),
                        Err(e) => eprintln!("[win] Failed saving setting: {e}"),
                    }
                } else {
                    eprintln!(
                "[win] Autonomous local Windows execution (.colab/pad) -> '{}' for this session (append `--save` to persist).",
                if *win_exec_enabled { "on" } else { "off" }
            );
                }
            }
            Ok(crate::pad::WinReplCommand::Timeout { secs, save }) => {
                if let Some(s) = secs {
                    *win_timeout_secs = s;
                    if let Ok(mut st) = shared_clip.lock() {
                        st.win_timeout_secs = *win_timeout_secs;
                    }
                }
                if save {
                    match save_win_timeout_setting(*win_timeout_secs) {
                        Ok(p) => eprintln!(
                            "[win] Default win_exec timeout -> {}s (saved to {}).",
                            *win_timeout_secs,
                            p.display()
                        ),
                        Err(e) => eprintln!("[win] Failed saving win timeout: {e}"),
                    }
                } else if secs.is_some() {
                    eprintln!(
                "[win] Default win_exec timeout -> {}s for this session (append `--save` to persist).",
                *win_timeout_secs
            );
                } else {
                    eprintln!(
                "[win] Current win_exec timeout: {}s (use `/win timeout <10..1800> [--save]`).",
                *win_timeout_secs
            );
                }
            }
            Ok(crate::pad::WinReplCommand::Pull {
                remote_sub,
                local_dst,
            }) => {
                if let Some(ref tx) = *active_pad_transport {
                    match crate::pad::pull_files_from_pad(
                        tx,
                        workspace_root,
                        remote_sub.as_deref(),
                        local_dst.as_deref(),
                    )
                    .await
                    {
                        Ok((cnt, bytes, dst)) => eprintln!(
                            "[win] Pulled {cnt} file(s) ({bytes} bytes) -> '{}'.",
                            dst.display()
                        ),
                        Err(e) => {
                            eprintln!("[win] Pull failed: {e}");
                            pending_pasted_lines.clear();
                        }
                    }
                } else {
                    eprintln!("[win] Remote scratchpad transport is offline; cannot pull.");
                    pending_pasted_lines.clear();
                }
            }
            Ok(crate::pad::WinReplCommand::Push { sub }) => {
                if let Some(ref tx) = *active_pad_transport {
                    let base_pad = workspace_root.join(".colab").join("pad");
                    let scan_dir = match sub.as_deref() {
                        Some(raw_s) => match crate::pad::validate_safe_rel_path(raw_s) {
                            Ok(clean) if !clean.is_empty() => {
                                base_pad.join(clean.replace('/', std::path::MAIN_SEPARATOR_STR))
                            }
                            Ok(_) => base_pad.clone(),
                            Err(e) => {
                                eprintln!("[win] Invalid subpath: {e}");
                                pending_pasted_lines.clear();
                                return true;
                            }
                        },
                        None => base_pad.clone(),
                    };
                    match crate::pad::push_local_pad_dir_to_remote(tx, &base_pad, &scan_dir)
                .await
            {
                Ok((cnt, bytes)) => eprintln!(
                    "[win] Pushed {cnt} file(s) ({bytes} bytes) from '{}' -> /content/scratch/work.",
                    scan_dir.display()
                ),
                Err(e) => {
                    eprintln!("[win] Push failed: {e}");
                    pending_pasted_lines.clear();
                }
            }
                } else {
                    eprintln!("[win] Remote scratchpad transport is offline; cannot push.");
                    pending_pasted_lines.clear();
                }
            }
            Ok(crate::pad::WinReplCommand::Run {
                pull_before,
                push_after,
                root_mode,
                workdir,
                timeout_secs,
                command,
            }) => {
                let payload = json!({
                    "command": command,
                    "workdir": workdir,
                    "root": root_mode,
                    "sync_from_pad": pull_before,
                    "sync_to_pad": push_after,
                    "timeout_secs": timeout_secs.unwrap_or(*win_timeout_secs),
                })
                .to_string();
                let (report, summary, exit_code) = crate::pad::execute_win_tool_detailed(
                    (*active_pad_transport).as_ref(),
                    workspace_root,
                    &payload,
                    *win_timeout_secs,
                    root_mode || *dev_root_enabled,
                )
                .await;
                eprintln!("[win] {summary}\n{report}");
                if exit_code != Some(0) {
                    pending_pasted_lines.clear();
                }
            }
        }
        return true;
    }

    if let Some(upd_parsed) = crate::update::ChatUpdateCommand::parse(trimmed) {
        let _ = rl.add_history_entry(trimmed);
        match upd_parsed {
            Err(e) => {
                eprintln!("[update] {e}");
                pending_pasted_lines.clear();
            }
            Ok(cmd) => match crate::state::SettingsStore::new() {
                Ok(store) => {
                    let msg = crate::update::execute_chat_update_command(cmd, &store).await;
                    eprintln!("{msg}");
                }
                Err(e) => {
                    eprintln!("[update] Could not open settings store: {e}");
                    pending_pasted_lines.clear();
                }
            },
        }
        return true;
    }

    if let Some(dev_parsed) = crate::pad::DevReplCommand::parse(trimmed) {
        match dev_parsed {
            Err(e) => {
                eprintln!("[dev] {e}");
                pending_pasted_lines.clear();
            }
            Ok(crate::pad::DevReplCommand::Help) => {
                eprintln!("{}", crate::pad::format_dev_help());
            }
            Ok(crate::pad::DevReplCommand::Status) => {
                let tx_label = active_pad_transport
                    .as_ref()
                    .map(|t| t.kind_label())
                    .unwrap_or("offline");
                let (_, pad_exists, pad_files, pad_bytes, pad_bins) =
                    crate::pad::inspect_local_pad_sandbox(workspace_root);
                eprintln!(
                    "[dev] Developer Mode: {} | workspace-root win_exec: {} | tool hops: {}\n\
             \x20 LLM endpoint: {} | pad transport: {} (local_pad_port={}) | keepalive: {}\n\
             \x20 Workspace root: {}\n\
             \x20 Local .colab/pad: exists={} | files={} ({} B) | win binaries={}",
                    if *dev_mode_enabled { "on" } else { "off" },
                    if *dev_root_enabled { "on" } else { "off" },
                    format_tool_hops_label(*configured_tool_hops),
                    *active_base_url,
                    tx_label,
                    (*active_local_pad_port)
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "none".to_string()),
                    if crate::pad::is_runtime_keepalive_enabled() {
                        "on (240s)"
                    } else {
                        "off"
                    },
                    workspace_root.display(),
                    if pad_exists { "yes" } else { "no" },
                    pad_files,
                    pad_bytes,
                    if pad_bins.is_empty() {
                        "none".to_string()
                    } else {
                        pad_bins.join(", ")
                    }
                );
            }
            Ok(crate::pad::DevReplCommand::Toggle { enable, save }) => {
                *dev_mode_enabled = enable.unwrap_or(!*dev_mode_enabled);
                if let Ok(mut st) = shared_clip.lock() {
                    st.dev_mode_enabled = *dev_mode_enabled;
                }
                let label = if *dev_mode_enabled { "on" } else { "off" };
                if save {
                    match save_dev_mode_setting(*dev_mode_enabled) {
                        Ok(p) => eprintln!(
                            "[dev] Developer Mode telemetry -> '{label}' (saved to {}).",
                            p.display()
                        ),
                        Err(e) => {
                            eprintln!("[dev] Failed saving Developer Mode setting: {e}")
                        }
                    }
                } else {
                    eprintln!(
                "[dev] Developer Mode telemetry -> '{label}' for this session (append `--save` to persist)."
            );
                }
            }
            Ok(crate::pad::DevReplCommand::Root { enable, save }) => {
                *dev_root_enabled = enable.unwrap_or(!*dev_root_enabled);
                if let Ok(mut st) = shared_clip.lock() {
                    st.dev_root_enabled = *dev_root_enabled;
                }
                let label = if *dev_root_enabled { "on" } else { "off" };
                if save {
                    match save_dev_root_setting(*dev_root_enabled) {
                Ok(p) => eprintln!(
                    "[dev] Autonomous workspace-root win_exec(root=true) -> '{label}' (saved to {}).",
                    p.display()
                ),
                Err(e) => eprintln!("[dev] Failed saving dev root setting: {e}"),
            }
                } else {
                    eprintln!(
                "[dev] Autonomous workspace-root win_exec(root=true) -> '{label}' for this session (append `--save` to persist)."
            );
                }
            }
        }
        return true;
    }

    if let Some(pad_parsed) = crate::pad::PadReplCommand::parse(trimmed) {
        match pad_parsed {
            Err(e) => {
                eprintln!("[pad] {e}");
                pending_pasted_lines.clear();
            }
            Ok(crate::pad::PadReplCommand::Help) => {
                eprintln!("{}", crate::pad::format_pad_help());
            }
            Ok(crate::pad::PadReplCommand::Win { enable, save }) => {
                *win_exec_enabled = enable.unwrap_or(!*win_exec_enabled);
                if let Ok(mut st) = shared_clip.lock() {
                    st.win_exec_enabled = *win_exec_enabled;
                }
                if save {
                    match save_win_exec_setting(*win_exec_enabled) {
                        Ok(p) => eprintln!(
                    "[win] Autonomous local Windows execution (.colab/pad) -> '{}' (saved to {}).",
                    if *win_exec_enabled { "on" } else { "off" },
                    p.display()
                ),
                        Err(e) => eprintln!("[win] Failed saving setting: {e}"),
                    }
                } else {
                    eprintln!(
                "[win] Autonomous local Windows execution (.colab/pad) -> '{}' for this session (append `--save` to persist).",
                if *win_exec_enabled { "on" } else { "off" }
            );
                }
            }
            Ok(crate::pad::PadReplCommand::Auto { enable, save }) => {
                if (*active_pad_transport).is_none() {
                    eprintln!(
                "[pad] Scratchpad requires an active Colab session (currently connected to a standalone local endpoint)."
            );
                    pending_pasted_lines.clear();
                } else {
                    let next_val = enable.unwrap_or(!*pad_auto_enabled);
                    *pad_auto_enabled = next_val;
                    if let Ok(mut st) = shared_clip.lock() {
                        st.pad_auto_enabled = *pad_auto_enabled;
                    }
                    if save {
                        match save_pad_auto_setting(*pad_auto_enabled, config_override) {
                            Ok(p) => eprintln!(
                                "[pad] Autonomous LLM scratchpad tools -> '{}' (saved to {}).",
                                if *pad_auto_enabled { "on" } else { "off" },
                                p.display()
                            ),
                            Err(e) => eprintln!("[pad] Failed saving setting: {e}"),
                        }
                    } else {
                        eprintln!(
                    "[pad] Autonomous LLM scratchpad tools -> '{}' for this session (append `--save` to persist).",
                    if *pad_auto_enabled { "on" } else { "off" }
                );
                    }
                }
            }
            Ok(other_cmd) => {
                if let Some(ref pad_tx) = *active_pad_transport {
                    if let Err(e) =
                        crate::pad::execute_pad_repl_command(&other_cmd, pad_tx, workspace_root)
                            .await
                    {
                        eprintln!("[pad] Error: {e}");
                        pending_pasted_lines.clear();
                    }
                } else {
                    eprintln!(
                "[pad] No Colab runtime attached to this chat session. Connect with `colab chat -s <session>` or use `colab pad ...`."
            );
                    pending_pasted_lines.clear();
                }
            }
        }
        return true;
    }
    if trimmed == "/sources" {
        let _ = rl.add_history_entry(trimmed);
        if let Ok(st) = shared_clip.lock() {
            eprintln!("{}", st.source_ledger.format_sources_report());
        }
        return true;
    }
    if trimmed == "/note" || trimmed.starts_with("/note ") {
        let _ = rl.add_history_entry(trimmed);
        let rest = trimmed.strip_prefix("/note").unwrap_or("").trim();
        let mut parts = rest.splitn(3, char::is_whitespace);
        let id_opt = parts.next().filter(|s| !s.is_empty());
        let score_opt = parts
            .next()
            .and_then(|s| s.trim().parse::<u8>().ok())
            .filter(|&sc| sc <= 3);
        let note_opt = parts
            .next()
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty());

        match (id_opt, score_opt) {
            (Some(id), Some(sc)) => {
                if let Ok(mut st) = shared_clip.lock() {
                    match st.source_ledger.annotate(id, sc, note_opt) {
                        Ok(entry) => eprintln!(
                            "[colab] Updated [{}] -> score={}/3 | license={} | {}{}",
                            entry.id,
                            entry.effective_score(),
                            entry.license_label(),
                            entry.title,
                            entry
                                .note
                                .as_deref()
                                .map(|n| format!(" — \"{n}\""))
                                .unwrap_or_default()
                        ),
                        Err(e) => eprintln!("[colab] {e}"),
                    }
                }
            }
            _ => eprintln!(
                "[colab] Usage: /note <S1> <0..3> [note]  (0=dead-end, 1=background, 2=retain breadcrumb, 3=critical)"
            ),
        }
        return true;
    }
    if trimmed == "/think" || trimmed.starts_with("/think ") {
        let _ = rl.add_history_entry(trimmed);
        let rest = trimmed.strip_prefix("/think").unwrap_or("").trim();
        if rest.is_empty() {
            let saved_note = load_saved_thinking_mode()
                .map(|m| format!("saved in settings.json: {}", m.as_str()))
                .unwrap_or_else(|| "not saved in settings.json (default: on)".to_string());
            eprintln!(
                "[colab] Active thinking mode: {} ({})",
                (*thinking_mode).as_str(),
                saved_note
            );
            eprintln!(
                "[colab] Usage: /think <on|hide|off> [--save]  (on = dim live reasoning, hide = compact counter, off = skip model thinking)"
            );
            return true;
        }
        let mut save_flag = false;
        let mut mode_token: Option<&str> = None;
        for tok in rest.split_whitespace() {
            if matches!(tok, "--save" | "-s" | "save") {
                save_flag = true;
            } else if mode_token.is_none() {
                mode_token = Some(tok);
            } else {
                mode_token = Some("");
                break;
            }
        }
        let target_mode = match mode_token {
            None => Some(*thinking_mode),
            Some(m) => ThinkingMode::parse(m),
        };
        match target_mode {
            Some(new_mode) => {
                *thinking_mode = new_mode;
                if save_flag {
                    match save_thinking_mode_to_profile(*thinking_mode) {
                        Ok(p) => eprintln!(
                            "[colab] Thinking mode -> '{}' (saved persistently to '{}').",
                            (*thinking_mode).as_str(),
                            p.display()
                        ),
                        Err(e) => eprintln!(
                            "[colab] Thinking mode -> '{}' for this session, failed saving to settings.json: {e}",
                            (*thinking_mode).as_str()
                        ),
                    }
                } else {
                    eprintln!(
                        "[colab] Thinking mode -> '{}' for this session (append `--save` to persist in ~/.config/colab-cli/settings.json).",
                        (*thinking_mode).as_str()
                    );
                }
            }
            None => {
                eprintln!("[colab] Invalid thinking mode. Usage: /think <on|hide|off> [--save]")
            }
        }
        return true;
    }
    if trimmed == "/history" || trimmed.starts_with("/history ") {
        let _ = rl.add_history_entry(trimmed);
        let arg = trimmed.strip_prefix("/history").unwrap_or("").trim();
        let limit = if arg.is_empty() {
            Some(20usize)
        } else if arg.eq_ignore_ascii_case("all") {
            None
        } else {
            match arg.parse::<usize>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    eprintln!("[colab] Usage: /history [count | all]");
                    return true;
                }
            }
        };
        if let Ok(st) = shared_clip.lock() {
            let replay = render_resumed_scrollback(&st.transcript, limit);
            if replay.is_empty() {
                eprintln!("[colab] No conversation turns in RAM yet.");
            } else {
                println!("\n{replay}");
            }
        }
        return true;
    }
    if trimmed == "/transcript" || trimmed.starts_with("/transcript ") {
        let _ = rl.add_history_entry(trimmed);
        let arg = trimmed
            .strip_prefix("/transcript")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Ok(mut st) = shared_clip.lock() {
            match save_transcript_from_shared(&mut st, arg) {
                Ok((dst, turns, bytes)) => eprintln!(
                    "[colab] Saved resumable transcript ({} msg(s), {} bytes) -> {}",
                    turns,
                    bytes,
                    dst.display()
                ),
                Err(e) => eprintln!("[colab] {e}"),
            }
        }
        return true;
    }
    if trimmed == "/resume" || trimmed.starts_with("/resume ") {
        let _ = rl.add_history_entry(trimmed);
        let arg = trimmed
            .strip_prefix("/resume")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tpath = resolve_transcript_path(workspace_root, arg);
        match fs::read_to_string(&tpath).and_then(|raw| {
            parse_resumable_transcript(&raw)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }) {
            Ok(parsed) => {
                if parsed.user_system_override.is_some() {
                    *user_system_override = parsed.user_system_override;
                }
                history.clear();
                let combined =
                    compose_system_message(pinned_block, (*user_system_override).as_deref());
                if let Some(ref c) = combined {
                    history.push(ChatMessage {
                        role: "system".to_string(),
                        content: c.clone(),
                    });
                }
                let active_count = parsed.active_messages.len();
                let logged_count = parsed.transcript_turns.len();
                history.extend(parsed.active_messages);
                ctx_stats.last_exact_context_tokens = None;
                pending_attachment.clear();
                *last_failed_user_msg = None;

                if let Ok(mut st) = shared_clip.lock() {
                    st.user_system_override = (*user_system_override).clone();
                    st.transcript.clear();
                    if let Some(c) = combined {
                        st.transcript.push(TranscriptTurn {
                            role: "system".to_string(),
                            content: c,
                            removed_from_context: false,
                        });
                    }
                    st.last_user_prompt = parsed
                        .transcript_turns
                        .iter()
                        .rev()
                        .find(|t| t.role == "user")
                        .map(|t| t.content.clone());
                    st.last_model_reply = parsed
                        .transcript_turns
                        .iter()
                        .rev()
                        .find(|t| t.role == "assistant")
                        .map(|t| t.content.clone());
                    st.transcript.extend(parsed.transcript_turns);
                    st.last_saved_transcript_len = st.transcript.len();
                    st.source_ledger.restore_entries(parsed.sources);
                    refresh_eviction_breadcrumbs(history, &st.source_ledger);
                }
                if let Ok(st) = shared_clip.lock() {
                    for t in &st.transcript {
                        if t.role == "user" {
                            let (_f, clean_p) = split_attachments_from_user_prompt(&t.content);
                            if !clean_p.trim().is_empty() {
                                let _ = rl.add_history_entry(clean_p);
                            }
                        }
                    }
                    let replay = render_resumed_scrollback(&st.transcript, Some(20));
                    if !replay.is_empty() {
                        println!("\n{replay}");
                    }
                }
                eprintln!(
                    "[colab] Resumed '{}' -> {} active message(s) ({} logged turns; pinned KV prefix preserved at index 0).",
                    tpath.display(),
                    active_count,
                    logged_count
                );
            }
            Err(e) => eprintln!(
                "[colab] Could not resume transcript '{}': {e}",
                tpath.display()
            ),
        }
        return true;
    }
    if trimmed == "/endpoint" || trimmed.starts_with("/endpoint ") {
        let _ = rl.add_history_entry(trimmed);
        let arg = trimmed.strip_prefix("/endpoint").unwrap_or("").trim();
        if arg.is_empty() {
            let healthy = is_endpoint_healthy(http, &*active_base_url).await;
            eprintln!(
                "[colab] Active endpoint: {} ({}) | Max context: {}",
                *active_base_url,
                if healthy { "healthy" } else { "unreachable" },
                (*server_max_ctx)
                    .map(|m| format!("{} tok", format_u64_commas(m)))
                    .unwrap_or_else(|| "unknown".to_string())
            );
            eprintln!("[colab] Usage: /endpoint <host:port | http://host:port> (hot-swaps inference server while keeping all in-RAM history)");
            return true;
        }
        match normalize_endpoint_base_url(arg) {
            Ok(new_url) => {
                *_tunnel_guard = None;
                *active_local_pad_port = None;
                if matches!(
                    *active_pad_transport,
                    Some(crate::pad::PadTransport::Bridge { .. })
                ) {
                    *active_pad_transport = match (session_name, pad_kernel.clone()) {
                        (Some(sn), Some(params)) => {
                            if let Some(existing) =
                                crate::pad::try_connect_existing_bridge(http, sn).await
                            {
                                Some(existing)
                            } else {
                                Some(crate::pad::PadTransport::Kernel {
                                    session_name: sn.to_string(),
                                    params,
                                })
                            }
                        }
                        _ => None,
                    };
                    if let Ok(mut st) = shared_clip.lock() {
                        st.pad_transport = (*active_pad_transport).clone();
                        st.pad_auto_enabled =
                            *pad_auto_enabled && (*active_pad_transport).is_some();
                    }
                }
                *using_custom_endpoint = true;
                *active_base_url = new_url;
                let healthy = is_endpoint_healthy(http, &*active_base_url).await;
                *server_max_ctx = fetch_server_max_context(http, &*active_base_url).await;
                ctx_stats.last_exact_context_tokens = None;
                if healthy {
                    *backend_offline = false;
                    eprintln!(
                        "[colab] Hot-swapped endpoint -> {} (healthy | max window: {} | {} in-RAM message(s) carried over).",
                        *active_base_url,
                        (*server_max_ctx)
                            .map(|m| format!("{} tok", format_u64_commas(m)))
                            .unwrap_or_else(|| "auto".to_string()),
                        history.len()
                    );
                    if (*last_failed_user_msg).is_some() {
                        eprintln!("[colab] Tip: Type `/retry` to re-send your last interrupted prompt on this endpoint.");
                    }
                } else {
                    *backend_offline = true;
                    eprintln!(
                        "[colab] Switched endpoint -> {}, but /health and /v1/models did not respond yet.",
                        *active_base_url
                    );
                }
            }
            Err(e) => eprintln!("[colab] {e}"),
        }
        return true;
    }
    if matches!(trimmed, "/ctx" | "/context") {
        let _ = rl.add_history_entry(trimmed);
        if (*server_max_ctx).is_none() {
            *server_max_ctx = fetch_server_max_context(http, &*active_base_url).await;
        }
        let report = render_ctx_report(
            history,
            *server_max_ctx,
            active_preset_dir.as_deref(),
            pinned_files,
            pinned_bytes,
            (*user_system_override).as_deref(),
            ctx_stats,
        );
        eprintln!("{report}");
        return true;
    }
    if trimmed == "/pinned" {
        let _ = rl.add_history_entry(trimmed);
        if let Some(ref pdir) = active_preset_dir {
            eprintln!(
                "[colab] Pinned preset dir: '{}' — {} file(s), {} bytes (~{} tokens) locked in token-0 KV prefix.",
                pdir.display(),
                pinned_files,
                pinned_bytes,
                pinned_bytes.div_ceil(4)
            );
        } else {
            eprintln!(
                "[colab] No pinned preset directory active. Put UTF-8 files in '.colab/context' or pass --preset-dir <DIR>."
            );
        }
        return true;
    }
    if matches!(trimmed, "/clear" | "/reset") {
        let _ = rl.add_history_entry(trimmed);
        history.retain(|m| m.role == "system");
        pending_attachment.clear();
        *last_failed_user_msg = None;
        if let Ok(mut st) = shared_clip.lock() {
            st.transcript.retain(|t| t.role == "system");
            st.last_model_reply = None;
            st.last_user_prompt = None;
            st.source_ledger.clear();
        }
        ctx_stats.last_exact_context_tokens = None;
        eprintln!("[colab] Cleared in-RAM conversation turns (pinned KV prefix preserved).");
        return true;
    }
    if trimmed == "/copy" || trimmed.starts_with("/copy ") {
        let _ = rl.add_history_entry(trimmed);
        let arg = trimmed.strip_prefix("/copy").unwrap_or("").trim();
        handle_copy_command(arg, shared_clip);
        return true;
    }
    if trimmed == "/save" || trimmed.starts_with("/save ") {
        let _ = rl.add_history_entry(trimmed);
        let arg = trimmed.strip_prefix("/save").unwrap_or("").trim();
        handle_save_command(arg, workspace_root, shared_clip);
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("/system ") {
        let _ = rl.add_history_entry(trimmed);
        let sys_text = rest.trim().to_string();
        *user_system_override = if sys_text.is_empty() {
            None
        } else {
            Some(sys_text)
        };
        history.retain(|m| m.role != "system");
        let combined = compose_system_message(pinned_block, (*user_system_override).as_deref());
        if let Ok(mut st) = shared_clip.lock() {
            st.user_system_override = (*user_system_override).clone();
            st.transcript.retain(|t| t.role != "system");
            if let Some(ref c) = combined {
                st.transcript.insert(
                    0,
                    TranscriptTurn {
                        role: "system".to_string(),
                        content: c.clone(),
                        removed_from_context: false,
                    },
                );
            }
        }
        if let Some(c) = combined {
            history.insert(
                0,
                ChatMessage {
                    role: "system".to_string(),
                    content: c,
                },
            );
        }
        eprintln!("[colab] Updated in-RAM system prompt (pinned KV prefix preserved at index 0).");
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("/attach ") {
        let _ = rl.add_history_entry(trimmed);
        let raw_p = rest.trim().trim_matches('"');
        let candidate = {
            let p = PathBuf::from(raw_p);
            if p.is_absolute() {
                p
            } else {
                workspace_root.join(p)
            }
        };
        let remaining_attach = attach_budget.saturating_sub(pending_attachment.len());
        match read_clean_utf8_file(&candidate, remaining_attach) {
            Ok(Some(content)) => {
                let label = candidate
                    .strip_prefix(workspace_root)
                    .unwrap_or(&candidate)
                    .to_string_lossy()
                    .replace('\\', "/");
                let len = content.len();
                pending_attachment.push_str(&format!(
                    "--- BEGIN FILE: {label} ---\n{content}\n--- END FILE: {label} ---\n\n"
                ));
                eprintln!(
                    "[colab] Queued '{}' ({} bytes) for your next message.",
                    label, len
                );
            }
            Ok(None) => eprintln!(
                "[colab] Skipped '{}' (binary, non-UTF8, symlink, or non-regular file).",
                candidate.display()
            ),
            Err(e) => eprintln!("[colab] Could not attach '{}': {e}", candidate.display()),
        }
        return true;
    }

    false
}
