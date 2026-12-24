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

pub(super) fn copy_to_os_clipboard(text: &str) -> Result<()> {
    #[cfg(windows)]
    {
        clipboard_win::set_clipboard_string(text)
            .map_err(|e| anyhow!("Windows clipboard error: {e}"))
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        bail!("Direct OS clipboard copy is currently enabled on Windows builds only.");
    }
}

/// Extracts the last fenced ``` code block from `text`, if any.
pub(super) fn extract_last_fenced_code_block(text: &str) -> Option<String> {
    let mut blocks: Vec<String> = Vec::new();
    let mut inside = false;
    let mut current: Vec<&str> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if inside {
                blocks.push(current.join("\n"));
                current.clear();
                inside = false;
            } else {
                inside = true;
                current.clear();
            }
        } else if inside {
            current.push(line);
        }
    }
    blocks.pop().filter(|b| !b.trim().is_empty())
}

pub(super) fn notify_clipboard(msg: &str) {
    eprint!("\r\x1b[2K[colab] {msg}\n");
    let _ = io::stderr().flush();
}

pub(super) fn is_ignored_dir(name: &str) -> bool {
    (name.starts_with('.') && name != "." && name != "..")
        || IGNORED_DIR_NAMES
            .iter()
            .any(|ig| ig.eq_ignore_ascii_case(name))
}

pub(super) fn is_ignored_file(name: &str) -> bool {
    IGNORED_FILE_NAMES
        .iter()
        .any(|ig| ig.eq_ignore_ascii_case(name))
}

pub(super) fn read_clean_utf8_file(path: &Path, max_bytes: usize) -> Result<Option<String>> {
    let meta = fs::metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(None);
    }
    if meta.len() as usize > max_bytes {
        bail!(
            "'{}' is {} bytes, exceeding remaining budget ({} bytes).",
            path.display(),
            meta.len(),
            max_bytes
        );
    }
    let bytes = fs::read(path)?;
    if bytes
        .iter()
        .any(|&b| b == 0 || (b < 0x09) || (b > 0x0D && b < 0x20 && b != 0x1B))
    {
        return Ok(None);
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(Some(s.trim_start_matches('\u{feff}').to_string())),
        Err(_) => Ok(None),
    }
}

pub(super) fn collect_sorted_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(root)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if ft.is_dir() {
            if !is_ignored_dir(&name) {
                collect_sorted_files(&path, out)?;
            }
        } else if ft.is_file() && !is_ignored_file(&name) {
            out.push(path);
        }
    }
    Ok(())
}

/// Resolves an optional native bootstrap executable via `COLAB_SETUP_BIN` or `<workspace_root>/.colab/setup[.exe]`.
pub(super) fn find_optional_bootstrap_bin(workspace_root: &Path) -> Option<PathBuf> {
    if let Ok(env_bin) = std::env::var("COLAB_SETUP_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let local_bin_name = if cfg!(windows) { "setup.exe" } else { "setup" };
    let local_bin = workspace_root.join(".colab").join(local_bin_name);
    if local_bin.is_file() {
        Some(local_bin)
    } else {
        None
    }
}

/// Auto-resolves a default preset directory via `--preset-dir`, `.colab/context`, or `COLAB_PRESET_DIR`.
pub fn resolve_preset_dir(explicit: Option<&Path>, workspace_root: &Path) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    let local_ctx = workspace_root.join(".colab").join("context");
    if local_ctx.is_dir() {
        return Some(local_ctx);
    }
    if let Ok(env_dir) = std::env::var("COLAB_PRESET_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

/// Loads deterministic, sorted UTF-8 files from `preset_dir` for token-0 KV prefix pinning.
pub(super) fn load_pinned_prefix_context(
    preset_dir: &Path,
    max_bytes: usize,
) -> Result<(String, usize, usize)> {
    if !preset_dir.exists() {
        return Ok((String::new(), 0, 0));
    }
    let mut files = Vec::new();
    collect_sorted_files(preset_dir, &mut files)?;

    let mut remaining = max_bytes;
    let mut loaded_count = 0usize;
    let mut total_bytes = 0usize;
    let mut sections = Vec::new();

    for f in files {
        let rel = f
            .strip_prefix(preset_dir)
            .unwrap_or(&f)
            .to_string_lossy()
            .replace('\\', "/");
        match read_clean_utf8_file(&f, remaining) {
            Ok(Some(text)) => {
                let len = text.len();
                if len == 0 {
                    continue;
                }
                remaining = remaining.saturating_sub(len);
                total_bytes += len;
                loaded_count += 1;
                sections.push(format!(
                    "--- BEGIN PINNED FILE: {rel} ---\n{text}\n--- END PINNED FILE: {rel} ---"
                ));
            }
            Ok(None) => continue,
            Err(e) => {
                eprintln!("[colab] Skipping pinned file '{rel}': {e}");
            }
        }
    }

    if sections.is_empty() {
        return Ok((String::new(), 0, 0));
    }

    let block = format!(
        "Pinned workspace reference files (cached in KV prefix):\n\n{}",
        sections.join("\n\n")
    );
    Ok((block, loaded_count, total_bytes))
}

pub(super) fn compose_system_message(
    pinned_block: &str,
    user_system: Option<&str>,
) -> Option<String> {
    let sys = user_system.map(str::trim).unwrap_or("");
    match (!pinned_block.is_empty(), !sys.is_empty()) {
        (true, true) => Some(format!("{pinned_block}\n\n{sys}")),
        (true, false) => Some(pinned_block.to_string()),
        (false, true) => Some(sys.to_string()),
        (false, false) => None,
    }
}

pub(super) fn is_remote_mention_target(raw: &str) -> bool {
    crate::browse::is_remote_mention_prefix(raw)
}

pub(super) fn extract_remote_mention_targets(prompt: &str) -> Vec<String> {
    let mut targets: BTreeSet<String> = BTreeSet::new();
    let bytes = prompt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let valid_boundary = i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'\r' | b'\n' | b'(' | b'[' | b'{'
                );
            if valid_boundary && i + 1 < bytes.len() {
                let mut end = i + 1;
                if bytes[end] == b'"' {
                    end += 1;
                    let start_q = end;
                    while end < bytes.len() && bytes[end] != b'"' && bytes[end] != b'\n' {
                        end += 1;
                    }
                    let raw = &prompt[start_q..end];
                    if is_remote_mention_target(raw) {
                        targets.insert(raw.to_string());
                    }
                    i = (end + 1).min(bytes.len());
                    continue;
                } else {
                    while end < bytes.len()
                        && !matches!(
                            bytes[end],
                            b' ' | b'\t' | b'\r' | b'\n' | b')' | b']' | b'}' | b',' | b';'
                        )
                    {
                        end += 1;
                    }
                    let token = &prompt[i + 1..end];
                    let stripped = token
                        .trim_end_matches([':', '?', '!'])
                        .trim_end_matches('.');
                    if is_remote_mention_target(stripped) {
                        targets.insert(stripped.to_string());
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    targets.into_iter().collect()
}

pub(super) async fn expand_remote_mentions(
    prompt: &str,
    http: &Client,
    ledger: &mut crate::browse::SourceLedger,
    budget_bytes: usize,
) -> (String, usize, usize) {
    let targets = extract_remote_mention_targets(prompt);
    if targets.is_empty() || budget_bytes == 0 {
        return (String::new(), 0, 0);
    }

    let mut remaining = budget_bytes;
    let mut count = 0usize;
    let mut total_bytes = 0usize;
    let mut sections = Vec::new();

    for raw in targets {
        if remaining == 0 {
            break;
        }
        let per_item_cap = remaining.min(32 * 1024);
        match crate::browse::fetch_url_target(
            http,
            &raw,
            ledger,
            per_item_cap,
            crate::browse::SCORE_CRITICAL,
            false,
        )
        .await
        {
            Ok(fetched) => {
                remaining = remaining.saturating_sub(fetched.raw_bytes);
                count += 1;
                total_bytes += fetched.raw_bytes;
                eprintln!(
                    "[colab] Fetched [{}] {} (license: {}, {} bytes).",
                    fetched.entry.id,
                    fetched.entry.title,
                    fetched.entry.license_label(),
                    fetched.raw_bytes
                );
                sections.push(fetched.formatted_block);
            }
            Err(e) => {
                eprintln!("[colab] Could not fetch '@{raw}': {e}");
            }
        }
    }

    if sections.is_empty() {
        (String::new(), 0, 0)
    } else {
        (format!("{}\n\n", sections.join("\n\n")), count, total_bytes)
    }
}

/// Updates the retained provenance summary on the first non-system turn ONLY after context eviction,
/// leaving index-0 system prompt and active KV prefix undisturbed during normal turns.
pub(super) fn refresh_eviction_breadcrumbs(
    history: &mut [ChatMessage],
    ledger: &crate::browse::SourceLedger,
) {
    if ledger.is_empty() {
        return;
    }
    for msg in history.iter_mut() {
        if msg.role != "system" {
            if let Some(after_b) = msg.content.strip_prefix(RETAINED_LEDGER_BEGIN) {
                if let Some(end_idx) = after_b.find(RETAINED_LEDGER_END) {
                    msg.content = after_b[end_idx + RETAINED_LEDGER_END.len()..].to_string();
                }
            }
        }
    }
    let first_conv_idx = if history.first().map(|m| m.role.as_str()) == Some("system") {
        1usize
    } else {
        0usize
    };
    if first_conv_idx >= history.len() {
        return;
    }
    let mut active_blob = String::new();
    for msg in &history[first_conv_idx..] {
        active_blob.push_str(&msg.content);
        active_blob.push('\n');
    }
    if let Some(crumbs) = ledger.format_eviction_breadcrumbs(&active_blob) {
        let existing = &history[first_conv_idx].content;
        history[first_conv_idx].content =
            format!("{RETAINED_LEDGER_BEGIN}{crumbs}{RETAINED_LEDGER_END}{existing}");
    }
}

/// Scans `prompt` for inline `@path` tokens and expands matching local files or folders.
pub(super) fn expand_at_mentions(
    prompt: &str,
    workspace_root: &Path,
    budget_bytes: usize,
) -> (String, usize, usize) {
    let mut targets: BTreeSet<String> = BTreeSet::new();
    let bytes = prompt.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'@' {
            let valid_boundary = i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'\r' | b'\n' | b'(' | b'[' | b'{'
                );
            if valid_boundary && i + 1 < bytes.len() {
                let mut end = i + 1;
                if bytes[end] == b'"' {
                    end += 1;
                    let start_q = end;
                    while end < bytes.len() && bytes[end] != b'"' && bytes[end] != b'\n' {
                        end += 1;
                    }
                    let raw = &prompt[start_q..end];
                    if !raw.is_empty() {
                        targets.insert(raw.to_string());
                    }
                    i = (end + 1).min(bytes.len());
                    continue;
                } else {
                    while end < bytes.len()
                        && !matches!(
                            bytes[end],
                            b' ' | b'\t' | b'\r' | b'\n' | b')' | b']' | b'}' | b',' | b';'
                        )
                    {
                        end += 1;
                    }
                    let token = &prompt[i + 1..end];
                    let stripped = token.trim_end_matches([':', '?', '!']);
                    let raw = if matches!(stripped, "." | "..")
                        || stripped.ends_with("/.")
                        || stripped.ends_with("/..")
                        || stripped.ends_with("\\.")
                        || stripped.ends_with("\\..")
                    {
                        stripped
                    } else {
                        stripped.trim_end_matches('.')
                    };
                    if !raw.is_empty() {
                        targets.insert(raw.to_string());
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }

    if targets.is_empty() {
        return (String::new(), 0, 0);
    }

    let mut remaining = budget_bytes;
    let mut attached_files = 0usize;
    let mut attached_bytes = 0usize;
    let mut sections = Vec::new();

    let mut ordered_targets: Vec<String> = targets.into_iter().collect();
    ordered_targets.sort_by_key(|raw| {
        let p = PathBuf::from(raw);
        let full = if p.is_absolute() {
            p
        } else {
            workspace_root.join(p)
        };
        if full.is_file() {
            0usize
        } else {
            1usize
        }
    });

    for raw in ordered_targets {
        if is_remote_mention_target(&raw) {
            continue;
        }
        let candidate = {
            let p = PathBuf::from(&raw);
            if p.is_absolute() {
                p
            } else {
                workspace_root.join(&p)
            }
        };
        if !candidate.exists() {
            if raw.contains('/') || raw.contains('\\') {
                eprintln!("[colab] @mention path not found: '{}'", raw);
            }
            continue;
        }

        if candidate.is_file() {
            let label = candidate
                .strip_prefix(workspace_root)
                .unwrap_or(&candidate)
                .to_string_lossy()
                .replace('\\', "/");
            match read_clean_utf8_file(&candidate, remaining) {
                Ok(Some(content)) => {
                    let len = content.len();
                    remaining = remaining.saturating_sub(len);
                    attached_files += 1;
                    attached_bytes += len;
                    sections.push(format!(
                        "--- BEGIN FILE: {label} ---\n{content}\n--- END FILE: {label} ---"
                    ));
                }
                Ok(None) => {
                    eprintln!("[colab] Skipped binary/non-UTF8 file '@{raw}'.");
                }
                Err(e) => {
                    eprintln!("[colab] Could not attach '@{raw}': {e}");
                }
            }
        } else if candidate.is_dir() {
            let mut dir_files = Vec::new();
            if let Err(e) = collect_sorted_files(&candidate, &mut dir_files) {
                eprintln!("[colab] Could not read directory '@{raw}': {e}");
                continue;
            }
            for f in dir_files {
                let label = f
                    .strip_prefix(workspace_root)
                    .unwrap_or(&f)
                    .to_string_lossy()
                    .replace('\\', "/");
                match read_clean_utf8_file(&f, remaining) {
                    Ok(Some(content)) => {
                        let len = content.len();
                        if len == 0 {
                            continue;
                        }
                        remaining = remaining.saturating_sub(len);
                        attached_files += 1;
                        attached_bytes += len;
                        sections.push(format!(
                            "--- BEGIN FILE: {label} ---\n{content}\n--- END FILE: {label} ---"
                        ));
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("[colab] Skipping large file while expanding '@{raw}': {e}");
                        continue;
                    }
                }
            }
        }
    }

    if sections.is_empty() {
        return (String::new(), 0, 0);
    }

    (
        format!("{}\n\n", sections.join("\n\n")),
        attached_files,
        attached_bytes,
    )
}
