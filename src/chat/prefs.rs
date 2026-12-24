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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingMode {
    On,
    Hide,
    Off,
}

impl ThinkingMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "show" | "1" => Some(Self::On),
            "hide" | "hidden" | "collapse" | "quiet" => Some(Self::Hide),
            "off" | "false" | "disable" | "none" | "0" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Hide => "hide",
            Self::Off => "off",
        }
    }
}

pub(super) fn load_saved_thinking_mode() -> Option<ThinkingMode> {
    let store = crate::state::SettingsStore::new().ok()?;
    let settings = store.load();
    settings
        .chat_thinking
        .as_deref()
        .and_then(ThinkingMode::parse)
}

pub(super) fn save_thinking_mode_to_profile(mode: ThinkingMode) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_thinking = Some(mode.as_str().to_string());
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn parse_web_mode_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "enable" | "enabled" => Some(true),
        "off" | "false" | "0" | "disable" | "disabled" => Some(false),
        _ => None,
    }
}

pub(super) fn load_saved_web_mode() -> Option<bool> {
    let store = crate::state::SettingsStore::new().ok()?;
    store.load().chat_web
}

pub(super) fn save_web_mode_to_profile(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_web = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn load_pad_preferences(config_override: Option<&Path>) -> (bool, bool) {
    let _ = config_override;
    if let Ok(store) = crate::state::SettingsStore::new() {
        let s = store.load();
        return (
            s.pad_autowarm.unwrap_or(true),
            s.chat_pad_auto.unwrap_or(true),
        );
    }
    (true, true)
}

pub(super) fn save_pad_auto_setting(
    enabled: bool,
    config_override: Option<&Path>,
) -> Result<PathBuf> {
    let _ = config_override;
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_pad_auto = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn parse_env_bool(name: &str) -> Option<bool> {
    let val = std::env::var(name).ok()?;
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

pub(super) fn load_win_and_emoji_preferences() -> (bool, bool) {
    let mut win_pref = false;
    let mut emoji_pref = false;
    if let Ok(store) = crate::state::SettingsStore::new() {
        let s = store.load();
        if let Some(w) = s.chat_win_exec {
            win_pref = w;
        }
        if let Some(e) = s.chat_emoji {
            emoji_pref = e;
        }
    }
    if let Some(env_w) = parse_env_bool("COLAB_WIN_EXEC") {
        win_pref = env_w;
    }
    if let Some(env_e) = parse_env_bool("COLAB_EMOJI") {
        emoji_pref = env_e;
    }
    (win_pref, emoji_pref)
}

pub(super) fn load_win_timeout_preference() -> u64 {
    let mut secs = crate::pad::DEFAULT_WIN_EXEC_TIMEOUT_SECS;
    if let Ok(store) = crate::state::SettingsStore::new() {
        if let Some(saved) = store.load().chat_win_timeout_secs {
            secs = crate::pad::clamp_tool_timeout_secs(Some(saved), secs);
        }
    }
    if let Ok(env_raw) = std::env::var("COLAB_WIN_TIMEOUT") {
        if let Ok(parsed) = env_raw.trim().parse::<u64>() {
            secs = crate::pad::clamp_tool_timeout_secs(Some(parsed), secs);
        }
    }
    secs
}

pub(super) fn save_win_timeout_setting(secs: u64) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_win_timeout_secs = Some(secs);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn load_dev_preferences(cli_dev: Option<&str>) -> (bool, bool) {
    let mut dev_mode = false;
    let mut dev_root = false;
    if let Ok(store) = crate::state::SettingsStore::new() {
        let s = store.load();
        if let Some(d) = s.chat_dev_mode {
            dev_mode = d;
        }
        if let Some(r) = s.chat_dev_root {
            dev_root = r;
        }
    }
    if let Some(env_d) = parse_env_bool("COLAB_DEV") {
        dev_mode = env_d;
    }
    if let Some(env_r) = parse_env_bool("COLAB_DEV_ROOT") {
        dev_root = env_r;
    }
    if let Some(flag) = cli_dev.and_then(parse_web_mode_flag) {
        dev_mode = flag;
    }
    (dev_mode, dev_root)
}

pub(super) fn save_dev_mode_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_dev_mode = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn save_dev_root_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_dev_root = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn format_chat_help_overview() -> &'static str {
    "[colab] Interactive Chat Commands & Multi-Command Chaining:\n\
     \x20 Multi-cmd:  Paste multiple slash/prompt lines together, chain slash commands with `;` or `&&`\n\
     \x20             (e.g. `/transcript t1; /clear; /resume t1`), or separate any commands/prompts with `;;`.\n\
     \x20 Scratchpad: /pad [help|status|use|add|clone|init|run|push|pull|auto|win]\n\
     \x20 Windows:    /win [help|status|on|off|run|pull|push|timeout] (local .colab/pad dir; `--root` for repo root)\n\
     \x20 Dev Mode:   /dev [help|status|on|off|root] [--save] (per-hop tool telemetry & workspace-root `win_exec`)\n\
     \x20 Updates:    /update [help|status|check|now|auto <on|off>|winget] (SHA-256 self-update & persistent auto-update)\n\
     \x20 Agent/Out:  /hops [unlimited|<N>] [--save], /emoji [on|off] [--save], /think [on|hide|off] [--save]\n\
     \x20 Web/Cite:   /web [on|off] [--save], /sources, /note <S#> <0-3> [note]\n\
     \x20 Session:    /ctx, /history [n|all], /transcript [name], /resume [name], /save [--full] <path>\n\
     \x20             /endpoint [host:port], /retry, /pinned, /copy, /paste, /attach, /system, /clear, /exit"
}

pub(super) fn save_win_exec_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_win_exec = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn save_emoji_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_emoji = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn parse_hops_value_token(tok: &str) -> Option<usize> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "0" | "unlimited" | "inf" | "infinite" | "off" | "none" | "unbounded" => Some(0),
        other => other.parse::<usize>().ok(),
    }
}

pub(super) fn load_tool_hops_preference() -> usize {
    let mut hops: usize = 0; // 0 = unlimited by default
    if let Ok(store) = crate::state::SettingsStore::new() {
        if let Some(saved) = store.load().chat_tool_hops {
            hops = saved;
        }
    }
    if let Ok(env_raw) = std::env::var("COLAB_TOOL_HOPS") {
        if let Some(parsed) = parse_hops_value_token(&env_raw) {
            hops = parsed;
        }
    }
    hops
}

pub(super) fn save_tool_hops_setting(hops: usize) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_tool_hops = Some(hops);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

pub(super) fn format_tool_hops_label(hops: usize) -> String {
    if hops == 0 {
        "unlimited".to_string()
    } else {
        hops.to_string()
    }
}

pub(super) fn parse_hops_slash_args(tail: &str) -> Result<(Option<usize>, bool)> {
    let mut save = false;
    let mut target: Option<usize> = None;
    for tok in tail.split_whitespace() {
        if tok.eq_ignore_ascii_case("--save") {
            save = true;
        } else if let Some(h) = parse_hops_value_token(tok) {
            target = Some(h);
        } else {
            bail!("Usage: /hops [unlimited|<N>] [--save] (unexpected '{tok}')");
        }
    }
    Ok((target, save))
}

pub(super) fn parse_toggle_slash_args(tail: &str, usage: &str) -> Result<(Option<bool>, bool)> {
    let mut save = false;
    let mut enable: Option<bool> = None;
    for tok in tail.split_whitespace() {
        match tok.to_ascii_lowercase().as_str() {
            "--save" => save = true,
            "on" | "true" | "1" => enable = Some(true),
            "off" | "false" | "0" => enable = Some(false),
            other => bail!("Usage: {usage} (unexpected '{other}')"),
        }
    }
    Ok((enable, save))
}

pub(super) fn parse_sse_chunk_filtered(
    raw: &str,
    allow_emoji: bool,
    think_filter: &mut crate::pad::EmojiStreamFilter,
    content_filter: &mut crate::pad::EmojiStreamFilter,
) -> std::result::Result<Value, serde_json::Error> {
    let mut v: Value = serde_json::from_str(raw)?;
    if !allow_emoji {
        crate::pad::filter_sse_chunk_emojis(&mut v, think_filter, content_filter);
    }
    Ok(v)
}

#[allow(dead_code)]
pub(super) fn build_combined_tool_definitions(
    include_web: bool,
    include_pad: bool,
) -> Option<Value> {
    build_combined_tool_definitions_all(include_web, include_pad, false)
}

pub(super) fn build_combined_tool_definitions_all(
    include_web: bool,
    include_pad: bool,
    include_win: bool,
) -> Option<Value> {
    build_combined_tool_definitions_ext(include_web, include_pad, include_win, false)
}

pub(super) fn build_combined_tool_definitions_ext(
    include_web: bool,
    include_pad: bool,
    include_win: bool,
    allow_win_root: bool,
) -> Option<Value> {
    let mut arr = Vec::new();
    if include_web {
        if let Some(w) = crate::browse::web_tool_definitions().as_array() {
            arr.extend(w.iter().cloned());
        }
    }
    if include_pad {
        if let Some(p) = crate::pad::pad_tool_definitions().as_array() {
            arr.extend(p.iter().cloned());
        }
    }
    if include_win {
        if let Some(win) = crate::pad::win_tool_definitions_for_mode(allow_win_root).as_array() {
            arr.extend(win.iter().cloned());
        }
    }
    if arr.is_empty() {
        None
    } else {
        Some(Value::Array(arr))
    }
}

#[allow(dead_code)]
pub(super) fn build_completion_wire_body(
    wire_messages: &[Value],
    max_tokens: i64,
    temperature: f64,
    thinking_mode: ThinkingMode,
    include_web_tools: bool,
) -> Value {
    build_completion_wire_body_with_pad(
        wire_messages,
        max_tokens,
        temperature,
        thinking_mode,
        include_web_tools,
        false,
    )
}

#[allow(dead_code)]
pub(super) fn build_completion_wire_body_with_pad(
    wire_messages: &[Value],
    max_tokens: i64,
    temperature: f64,
    thinking_mode: ThinkingMode,
    include_web_tools: bool,
    include_pad_tools: bool,
) -> Value {
    build_completion_wire_body_with_tools(
        wire_messages,
        max_tokens,
        temperature,
        thinking_mode,
        include_web_tools,
        include_pad_tools,
        false,
    )
}

pub(super) fn build_completion_wire_body_with_tools(
    wire_messages: &[Value],
    max_tokens: i64,
    temperature: f64,
    thinking_mode: ThinkingMode,
    include_web_tools: bool,
    include_pad_tools: bool,
    include_win_tools: bool,
) -> Value {
    build_completion_wire_body_with_tools_ext(
        wire_messages,
        max_tokens,
        temperature,
        thinking_mode,
        include_web_tools,
        include_pad_tools,
        include_win_tools,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_completion_wire_body_with_tools_ext(
    wire_messages: &[Value],
    max_tokens: i64,
    temperature: f64,
    thinking_mode: ThinkingMode,
    include_web_tools: bool,
    include_pad_tools: bool,
    include_win_tools: bool,
    allow_win_root: bool,
) -> Value {
    let mut body = json!({
        "messages": wire_messages,
        "stream": true,
        "cache_prompt": true,
        "timings_per_token": true,
        "stream_options": { "include_usage": true },
        "n_predict": max_tokens,
        "temperature": temperature,
    });
    if thinking_mode == ThinkingMode::Off {
        body["chat_template_kwargs"] = json!({ "enable_thinking": false });
        body["reasoning_budget"] = json!(0);
    }
    if let Some(tools) = build_combined_tool_definitions_ext(
        include_web_tools,
        include_pad_tools,
        include_win_tools,
        allow_win_root,
    ) {
        body["tools"] = tools;
    }
    body
}

#[cfg(test)]
pub(super) fn build_completion_request_body(
    messages: &[ChatMessage],
    max_tokens: i64,
    temperature: f64,
    thinking_mode: ThinkingMode,
) -> Value {
    let wire: Vec<Value> = messages
        .iter()
        .map(|m| json!({ "role": m.role, "content": m.content }))
        .collect();
    build_completion_wire_body_with_pad(&wire, max_tokens, temperature, thinking_mode, false, false)
}
