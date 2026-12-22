use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use rustyline::completion::{Completer, Pair};
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{
    Cmd, ConditionalEventHandler, Editor, Event, EventContext, EventHandler, Helper, KeyCode,
    KeyEvent, Modifiers, Movement, RepeatCount,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::auth::AuthProvider;
use crate::ssh::{self, PortForwardGuard};
use crate::state::SessionState;

const DEFAULT_PINNED_BUDGET_BYTES: usize = 16 * 1024;
const DEFAULT_ATTACH_BUDGET_BYTES: usize = 64 * 1024;

const IGNORED_DIR_NAMES: &[&str] = &[
    ".git",
    "target",
    "targets",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".idea",
    ".vscode",
    "dist",
    "build",
];

const IGNORED_FILE_NAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
];

#[derive(Clone, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Clone)]
struct TranscriptTurn {
    role: String,
    content: String,
    removed_from_context: bool,
}

#[derive(Default)]
struct SharedClipboardState {
    last_ctrl_a: Option<Instant>,
    last_alt_c: Option<Instant>,
    last_user_prompt: Option<String>,
    last_model_reply: Option<String>,
    transcript: Vec<TranscriptTurn>,
    workspace_root: PathBuf,
    user_system_override: Option<String>,
    last_saved_transcript_len: usize,
    source_ledger: crate::browse::SourceLedger,
    pad_transport: Option<crate::pad::PadTransport>,
    pad_auto_enabled: bool,
    win_exec_enabled: bool,
    emoji_enabled: bool,
    configured_tool_hops: usize,
    win_timeout_secs: u64,
    dev_mode_enabled: bool,
    dev_root_enabled: bool,
}

impl SharedClipboardState {
    fn format_full_transcript(&self) -> String {
        let mut out = String::new();
        for turn in &self.transcript {
            let tag = match turn.role.as_str() {
                "user" => "## User",
                "assistant" => "## Assistant",
                "system" => "## System",
                other => other,
            };
            if turn.removed_from_context {
                out.push_str(&format!(
                    "{tag} [removed from model context]\n{}\n\n",
                    turn.content
                ));
            } else {
                out.push_str(&format!("{tag}\n{}\n\n", turn.content));
            }
        }
        out.trim_end().to_string()
    }
}

fn copy_to_os_clipboard(text: &str) -> Result<()> {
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
fn extract_last_fenced_code_block(text: &str) -> Option<String> {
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

fn notify_clipboard(msg: &str) {
    eprint!("\r\x1b[2K[colab] {msg}\n");
    let _ = io::stderr().flush();
}

fn is_ignored_dir(name: &str) -> bool {
    (name.starts_with('.') && name != "." && name != "..")
        || IGNORED_DIR_NAMES
            .iter()
            .any(|ig| ig.eq_ignore_ascii_case(name))
}

fn is_ignored_file(name: &str) -> bool {
    IGNORED_FILE_NAMES
        .iter()
        .any(|ig| ig.eq_ignore_ascii_case(name))
}

fn read_clean_utf8_file(path: &Path, max_bytes: usize) -> Result<Option<String>> {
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

fn collect_sorted_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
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
fn find_optional_bootstrap_bin(workspace_root: &Path) -> Option<PathBuf> {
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
fn load_pinned_prefix_context(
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

fn compose_system_message(pinned_block: &str, user_system: Option<&str>) -> Option<String> {
    let sys = user_system.map(str::trim).unwrap_or("");
    match (!pinned_block.is_empty(), !sys.is_empty()) {
        (true, true) => Some(format!("{pinned_block}\n\n{sys}")),
        (true, false) => Some(pinned_block.to_string()),
        (false, true) => Some(sys.to_string()),
        (false, false) => None,
    }
}

const RETAINED_LEDGER_BEGIN: &str = "--- BEGIN RETAINED SOURCE LEDGER ---\n";
const RETAINED_LEDGER_END: &str = "\n--- END RETAINED SOURCE LEDGER ---\n\n";

fn is_remote_mention_target(raw: &str) -> bool {
    crate::browse::is_remote_mention_prefix(raw)
}

fn extract_remote_mention_targets(prompt: &str) -> Vec<String> {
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

async fn expand_remote_mentions(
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
fn refresh_eviction_breadcrumbs(history: &mut [ChatMessage], ledger: &crate::browse::SourceLedger) {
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
fn expand_at_mentions(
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

struct ChatHelper {
    workspace_root: PathBuf,
}

impl Completer for ChatHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &rustyline::Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let slice = &line[..pos];

        if !slice.contains(' ') && slice.starts_with('/') {
            let cmds = [
                "/attach ",
                "/clear",
                "/copy ",
                "/copy all",
                "/copy code",
                "/copy prompt",
                "/copy reply",
                "/ctx",
                "/dev",
                "/dev help",
                "/dev off",
                "/dev on",
                "/dev root",
                "/dev root off",
                "/dev root on",
                "/dev status",
                "/endpoint ",
                "/exit",
                "/history",
                "/emoji",
                "/emoji off",
                "/emoji on",
                "/help",
                "/hops",
                "/hops unlimited",
                "/note ",
                "/pad",
                "/pad add ",
                "/pad auto",
                "/pad auto off",
                "/pad auto on",
                "/pad clean",
                "/pad clone ",
                "/pad help",
                "/pad init ",
                "/pad ls",
                "/pad pull",
                "/pad push",
                "/pad run ",
                "/pad status",
                "/pad use ",
                "/pad win",
                "/pad win off",
                "/pad win on",
                "/paste",
                "/win",
                "/win help",
                "/win off",
                "/win on",
                "/win pull",
                "/win push",
                "/win run ",
                "/win status",
                "/win timeout ",
                "/pinned",
                "/resume ",
                "/retry",
                "/save ",
                "/sources",
                "/think",
                "/think hide",
                "/think off",
                "/think on",
                "/transcript",
                "/transcript ",
                "/system ",
                "/update",
                "/update auto",
                "/update auto off",
                "/update auto on",
                "/update auto toggle",
                "/update check",
                "/update check off",
                "/update check on",
                "/update help",
                "/update now",
                "/update now --force",
                "/update status",
                "/update winget",
                "/web",
                "/web off",
                "/web on",
            ];
            let matches: Vec<Pair> = cmds
                .iter()
                .filter(|c| c.starts_with(slice))
                .map(|c| Pair {
                    display: (*c).to_string(),
                    replacement: (*c).to_string(),
                })
                .collect();
            return Ok((0, matches));
        }

        if let Some(at_idx) = slice.rfind('@') {
            let valid_boundary = at_idx == 0
                || matches!(
                    slice.as_bytes()[at_idx - 1],
                    b' ' | b'\t' | b'\r' | b'\n' | b'(' | b'[' | b'{'
                );
            let typed = &slice[at_idx + 1..];
            if valid_boundary && !typed.contains([' ', '\t', '\n']) {
                const REMOTE_AT_PREFIXES: [&str; 6] = [
                    "crate:",
                    "docs:",
                    "gh:",
                    concat!("https", "://"),
                    "npm:",
                    "pypi:",
                ];
                let typed_lower = typed.to_ascii_lowercase();
                let remote_candidates: Vec<Pair> = REMOTE_AT_PREFIXES
                    .iter()
                    .filter(|p| p.starts_with(&typed_lower) && typed_lower.as_str() != **p)
                    .map(|p| {
                        let token = format!("@{p}");
                        Pair {
                            display: token.clone(),
                            replacement: token,
                        }
                    })
                    .collect();

                if typed.contains(':') {
                    return Ok((at_idx, remote_candidates));
                }

                let normalized = typed.replace('\\', "/");
                let (dir_prefix, file_prefix) = match normalized.rfind('/') {
                    Some(slash) => (&normalized[..=slash], &normalized[slash + 1..]),
                    None => ("", normalized.as_str()),
                };

                let search_dir = if dir_prefix.is_empty() {
                    self.workspace_root.clone()
                } else {
                    let p = PathBuf::from(dir_prefix);
                    if p.is_absolute() {
                        p
                    } else {
                        self.workspace_root.join(p)
                    }
                };

                let mut candidates = remote_candidates;
                if let Ok(entries) = fs::read_dir(&search_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        let Ok(ft) = entry.file_type() else {
                            continue;
                        };
                        if ft.is_dir() && is_ignored_dir(&name) {
                            continue;
                        }
                        if ft.is_file() && is_ignored_file(&name) {
                            continue;
                        }
                        if name
                            .to_ascii_lowercase()
                            .starts_with(&file_prefix.to_ascii_lowercase())
                        {
                            let suffix = if ft.is_dir() { "/" } else { "" };
                            let replacement = format!("@{dir_prefix}{name}{suffix}");
                            let display = format!("{name}{suffix}");
                            candidates.push(Pair {
                                display,
                                replacement,
                            });
                        }
                    }
                }
                candidates.sort_by(|a, b| a.display.cmp(&b.display));
                return Ok((at_idx, candidates));
            }
        }

        Ok((pos, Vec::new()))
    }
}

impl Hinter for ChatHelper {
    type Hint = String;
}

impl Highlighter for ChatHelper {}

impl Validator for ChatHelper {
    fn validate(&self, ctx: &mut ValidationContext<'_>) -> rustyline::Result<ValidationResult> {
        if ctx.input().ends_with('\\') {
            Ok(ValidationResult::Incomplete)
        } else {
            Ok(ValidationResult::Valid(None))
        }
    }
}

impl Helper for ChatHelper {}

/// Returns `true` ONLY when unread KEY_DOWN character events are already queued in the console
/// input buffer (i.e. a real clipboard paste burst), ignoring KEY_UP, modifier releases, and mouse events.
fn has_queued_paste_keydown() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            GetNumberOfConsoleInputEvents, GetStdHandle, PeekConsoleInputW, INPUT_RECORD,
            KEY_EVENT, STD_INPUT_HANDLE,
        };
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            let mut count: u32 = 0;
            if GetNumberOfConsoleInputEvents(handle, &mut count) == 0 || count == 0 {
                return false;
            }
            let mut buf: [INPUT_RECORD; 64] = std::mem::zeroed();
            let to_peek = count.min(buf.len() as u32);
            let mut read: u32 = 0;
            if PeekConsoleInputW(handle, buf.as_mut_ptr(), to_peek, &mut read) == 0 {
                return false;
            }
            for rec in &buf[..read as usize] {
                if rec.EventType == KEY_EVENT as u16 {
                    let ke = rec.Event.KeyEvent;
                    let ch = ke.uChar.UnicodeChar;
                    // Only count genuine key-down events carrying printable text, Tab, CR, or LF
                    if ke.bKeyDown != 0 && (ch == 9 || ch == 10 || ch == 13 || ch >= 32) {
                        return true;
                    }
                }
            }
            false
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

struct SmartEnterHandler;

impl ConditionalEventHandler for SmartEnterHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        _ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        if has_queued_paste_keydown() {
            Some(Cmd::Newline)
        } else {
            Some(Cmd::AcceptLine)
        }
    }
}

struct SmartCtrlAHandler {
    shared: Arc<Mutex<SharedClipboardState>>,
}

impl ConditionalEventHandler for SmartCtrlAHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        let now = Instant::now();
        if let Ok(mut st) = self.shared.lock() {
            let is_double = st
                .last_ctrl_a
                .map(|prev| now.duration_since(prev) <= Duration::from_millis(550))
                .unwrap_or(false);

            if is_double {
                st.last_ctrl_a = None;
                let full = st.format_full_transcript();
                if full.is_empty() {
                    notify_clipboard("Chat history is empty — nothing to copy yet.");
                } else if let Err(e) = copy_to_os_clipboard(&full) {
                    notify_clipboard(&format!("Clipboard error: {e}"));
                } else {
                    notify_clipboard(&format!(
                        "Copied full chat transcript ({} turns, {} chars) to clipboard.",
                        st.transcript.len(),
                        full.len()
                    ));
                }
                return Some(Cmd::Repaint);
            }

            st.last_ctrl_a = Some(now);
            let buf = ctx.line();
            if !buf.trim().is_empty() {
                match copy_to_os_clipboard(buf) {
                    Ok(()) => notify_clipboard(&format!(
                        "Copied current prompt draft ({} chars) to clipboard. (Double-tap Ctrl+A for full chat history)",
                        buf.len()
                    )),
                    Err(e) => notify_clipboard(&format!("Clipboard error: {e}")),
                }
            } else if let Some(ref last_p) = st.last_user_prompt {
                match copy_to_os_clipboard(last_p) {
                    Ok(()) => notify_clipboard(&format!(
                        "Copied last prompt ({} chars) to clipboard. (Double-tap Ctrl+A for full chat history)",
                        last_p.len()
                    )),
                    Err(e) => notify_clipboard(&format!("Clipboard error: {e}")),
                }
            } else {
                notify_clipboard("Prompt and history are empty.");
            }
        }
        Some(Cmd::Repaint)
    }
}

struct SmartAltCHandler {
    shared: Arc<Mutex<SharedClipboardState>>,
}

impl ConditionalEventHandler for SmartAltCHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        _ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        let now = Instant::now();
        if let Ok(mut st) = self.shared.lock() {
            let is_double = st
                .last_alt_c
                .map(|prev| now.duration_since(prev) <= Duration::from_millis(550))
                .unwrap_or(false);

            let Some(reply) = st.last_model_reply.clone() else {
                notify_clipboard("No model reply in history yet.");
                return Some(Cmd::Repaint);
            };

            if is_double {
                st.last_alt_c = None;
                match copy_to_os_clipboard(&reply) {
                    Ok(()) => notify_clipboard(&format!(
                        "Copied full last model reply ({} chars) to clipboard.",
                        reply.len()
                    )),
                    Err(e) => notify_clipboard(&format!("Clipboard error: {e}")),
                }
            } else {
                st.last_alt_c = Some(now);
                if let Some(code) = extract_last_fenced_code_block(&reply) {
                    match copy_to_os_clipboard(&code) {
                        Ok(()) => notify_clipboard(&format!(
                            "Copied last code block ({} chars) to clipboard. (Double-tap Alt+C for full reply)",
                            code.len()
                        )),
                        Err(e) => notify_clipboard(&format!("Clipboard error: {e}")),
                    }
                } else {
                    match copy_to_os_clipboard(&reply) {
                        Ok(()) => notify_clipboard(&format!(
                            "Copied last model reply ({} chars) to clipboard.",
                            reply.len()
                        )),
                        Err(e) => notify_clipboard(&format!("Clipboard error: {e}")),
                    }
                }
            }
        }
        Some(Cmd::Repaint)
    }
}

/// Normalizes a user-supplied endpoint (`8080`, `127.0.0.1:8080`, `http://localhost:11434/v1`)
/// into a clean base URL without a trailing `/v1` or trailing slash.
fn normalize_endpoint_base_url(raw: &str) -> Result<String> {
    let t = raw.trim().trim_end_matches('/');
    if t.is_empty() {
        bail!("Endpoint cannot be empty. Example: /endpoint 127.0.0.1:8080");
    }
    let with_scheme = if let Ok(port_only) = t.parse::<u16>() {
        format!("http://127.0.0.1:{port_only}")
    } else if t.starts_with("http://") || t.starts_with("https://") {
        t.to_string()
    } else {
        format!("http://{t}")
    };
    let cleaned = with_scheme
        .trim_end_matches('/')
        .strip_suffix("/v1/chat/completions")
        .or_else(|| with_scheme.trim_end_matches('/').strip_suffix("/v1"))
        .unwrap_or(with_scheme.trim_end_matches('/'))
        .to_string();

    if !cleaned.contains("://") {
        bail!("Invalid endpoint URL '{raw}'.");
    }
    Ok(cleaned)
}

/// Resolves a transcript target (`None` / `"latest"`, bare name `"refactor"`, or explicit path)
/// inside `<workspace_root>/.colab/transcripts/`.
fn resolve_transcript_path(workspace_root: &Path, arg: Option<&str>) -> PathBuf {
    let base_dir = workspace_root.join(".colab").join("transcripts");
    let raw = arg.map(str::trim).unwrap_or("");
    if raw.is_empty() || raw.eq_ignore_ascii_case("latest") {
        return base_dir.join("latest.md");
    }
    let trimmed = raw.trim_matches('"');
    let p = PathBuf::from(trimmed);
    if p.is_absolute() || trimmed.contains('/') || trimmed.contains('\\') {
        let mut full = if p.is_absolute() {
            p
        } else {
            workspace_root.join(p)
        };
        if full.extension().is_none() {
            full.set_extension("md");
        }
        full
    } else {
        let fname = if trimmed.ends_with(".md") {
            trimmed.to_string()
        } else {
            format!("{trimmed}.md")
        };
        base_dir.join(fname)
    }
}

#[derive(Default)]
struct LoadedTranscript {
    user_system_override: Option<String>,
    active_messages: Vec<ChatMessage>,
    transcript_turns: Vec<TranscriptTurn>,
    sources: Vec<crate::browse::SourceEntry>,
}

#[cfg(test)]
fn serialize_resumable_transcript(
    turns: &[TranscriptTurn],
    user_system_override: Option<&str>,
) -> String {
    serialize_resumable_transcript_with_sources(turns, user_system_override, &[])
}

/// Serializes the session into human-readable, losslessly resumable Markdown (including in-RAM SourceLedger metadata).
/// Stores only the user's custom `/system` override (never duplicating `.colab/context`, which reloads fresh at index 0).
fn serialize_resumable_transcript_with_sources(
    turns: &[TranscriptTurn],
    user_system_override: Option<&str>,
    sources: &[crate::browse::SourceEntry],
) -> String {
    let mut out = String::from("# colab chat transcript\n\n");
    if !sources.is_empty() {
        if let Ok(json_line) = serde_json::to_string(sources) {
            let safe_json = json_line.replace("-->", "\\u002d\\u002d\\u003e");
            out.push_str(&format!("<!-- colab-sources: {safe_json} -->\n\n"));
        }
    }

    if let Some(sys) = user_system_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("<!-- colab-turn: role=system active=true -->\n");
        out.push_str("## System\n");
        out.push_str(sys);
        out.push_str("\n\n");
    }

    for turn in turns {
        if turn.role == "system" {
            continue;
        }
        let active = !turn.removed_from_context;
        let heading = match (turn.role.as_str(), active) {
            ("user", true) => "## User",
            ("user", false) => "## User [removed from model context]",
            ("assistant", true) => "## Assistant",
            ("assistant", false) => "## Assistant [removed from model context]",
            (other, true) => other,
            (other, false) => other,
        };
        out.push_str(&format!(
            "<!-- colab-turn: role={} active={} -->\n{}\n{}\n\n",
            turn.role, active, heading, turn.content
        ));
    }

    out.trim_end().to_string() + "\n"
}

/// Parses a structured Markdown transcript saved by `Alt+S` / `/transcript` (also supporting plain `## User` / `## Assistant` headings).
fn parse_resumable_transcript(markdown: &str) -> Result<LoadedTranscript> {
    let mut loaded = LoadedTranscript::default();
    let mut cur_role: Option<String> = None;
    let mut cur_active = true;
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut skip_next_heading = false;
    let mut in_fence: Option<&'static str> = None;
    let mut in_attachment = false;

    let flush_turn =
        |role: Option<String>, active: bool, lines: &mut Vec<&str>, dest: &mut LoadedTranscript| {
            let Some(r) = role else {
                lines.clear();
                return;
            };
            let body = lines.join("\n").trim_matches('\n').to_string();
            lines.clear();
            if body.is_empty() && r != "assistant" {
                return;
            }
            if r == "system" {
                if active && !body.trim().is_empty() {
                    dest.user_system_override = Some(body);
                }
                return;
            }
            dest.transcript_turns.push(TranscriptTurn {
                role: r.clone(),
                content: body.clone(),
                removed_from_context: !active,
            });
            if active {
                dest.active_messages.push(ChatMessage {
                    role: r,
                    content: body,
                });
            }
        };

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        let trimmed_start = raw_line.trim_start();

        if cur_role.is_some() && !skip_next_heading {
            let fence_tok = if trimmed_start.starts_with("```") {
                Some("```")
            } else if trimmed_start.starts_with("~~~") {
                Some("~~~")
            } else {
                None
            };
            if let Some(ft) = fence_tok {
                match in_fence {
                    None => in_fence = Some(ft),
                    Some(active_f) if active_f == ft => in_fence = None,
                    Some(_) => {}
                }
                cur_lines.push(raw_line);
                continue;
            }
            if in_fence.is_none() {
                if !in_attachment
                    && (trimmed.starts_with("--- BEGIN FILE: ")
                        || trimmed.starts_with("--- BEGIN SOURCE ["))
                {
                    in_attachment = true;
                    cur_lines.push(raw_line);
                    continue;
                }
                if in_attachment {
                    if trimmed.starts_with("--- END FILE")
                        || trimmed.starts_with("--- END SOURCE [")
                    {
                        in_attachment = false;
                    }
                    cur_lines.push(raw_line);
                    continue;
                }
            } else {
                cur_lines.push(raw_line);
                continue;
            }
        }

        if let Some(src_json) = trimmed
            .strip_prefix("<!-- colab-sources:")
            .and_then(|s| s.strip_suffix("-->"))
        {
            if cur_role.is_none() {
                if let Ok(entries) =
                    serde_json::from_str::<Vec<crate::browse::SourceEntry>>(src_json.trim())
                {
                    loaded.sources = entries;
                }
                continue;
            }
        }
        if let Some(meta) = trimmed
            .strip_prefix("<!-- colab-turn:")
            .and_then(|s| s.strip_suffix("-->"))
        {
            flush_turn(cur_role.take(), cur_active, &mut cur_lines, &mut loaded);
            in_fence = None;
            in_attachment = false;
            let mut role_val = None;
            let mut active_val = true;
            for part in meta.split_whitespace() {
                if let Some(r) = part.strip_prefix("role=") {
                    role_val = Some(r.to_string());
                } else if let Some(a) = part.strip_prefix("active=") {
                    active_val = a != "false";
                }
            }
            cur_role = role_val;
            cur_active = active_val;
            skip_next_heading = true;
            continue;
        }

        if skip_next_heading {
            skip_next_heading = false;
            if trimmed.starts_with("## ") {
                continue;
            }
        }

        if cur_role.is_none() || !markdown.contains("<!-- colab-turn:") {
            if trimmed == "## User" || trimmed == "## User [removed from model context]" {
                flush_turn(cur_role.take(), cur_active, &mut cur_lines, &mut loaded);
                in_fence = None;
                in_attachment = false;
                cur_role = Some("user".to_string());
                cur_active = !trimmed.contains("[removed from model context]");
                continue;
            } else if trimmed == "## Assistant"
                || trimmed == "## Assistant [removed from model context]"
            {
                flush_turn(cur_role.take(), cur_active, &mut cur_lines, &mut loaded);
                in_fence = None;
                in_attachment = false;
                cur_role = Some("assistant".to_string());
                cur_active = !trimmed.contains("[removed from model context]");
                continue;
            } else if trimmed == "## System" && !markdown.contains("<!-- colab-turn:") {
                flush_turn(cur_role.take(), cur_active, &mut cur_lines, &mut loaded);
                in_fence = None;
                in_attachment = false;
                cur_role = Some("system".to_string());
                cur_active = true;
                continue;
            }
        }

        if cur_role.is_some() {
            cur_lines.push(raw_line);
        }
    }
    flush_turn(cur_role.take(), cur_active, &mut cur_lines, &mut loaded);

    Ok(loaded)
}

fn save_transcript_from_shared(
    st: &mut SharedClipboardState,
    arg: Option<&str>,
) -> Result<(PathBuf, usize, usize)> {
    let non_sys_count = st.transcript.iter().filter(|t| t.role != "system").count();
    if non_sys_count == 0 && st.user_system_override.is_none() {
        bail!("Chat history is empty — nothing to save yet.");
    }
    let dst = resolve_transcript_path(&st.workspace_root, arg);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = serialize_resumable_transcript_with_sources(
        &st.transcript,
        st.user_system_override.as_deref(),
        st.source_ledger.entries(),
    );
    fs::write(&dst, &payload)?;

    let latest = resolve_transcript_path(&st.workspace_root, None);
    if dst != latest {
        let _ = fs::write(&latest, &payload);
    }

    st.last_saved_transcript_len = st.transcript.len();
    Ok((dst, non_sys_count, payload.len()))
}

struct SmartAltSHandler {
    shared: Arc<Mutex<SharedClipboardState>>,
}

impl ConditionalEventHandler for SmartAltSHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        _ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        if let Ok(mut st) = self.shared.lock() {
            match save_transcript_from_shared(&mut st, None) {
                Ok((dst, turns, bytes)) => notify_clipboard(&format!(
                    "Saved resumable transcript ({} msg(s), {} bytes) -> {} (resume with `colab chat --resume`)",
                    turns,
                    bytes,
                    dst.display()
                )),
                Err(e) => notify_clipboard(&format!("{e}")),
            }
        }
        Some(Cmd::Repaint)
    }
}

/// Separates prepended `--- BEGIN FILE: ... ---` attachment blocks from the user's actual typed prompt
/// so replaying a resumed chat doesn't flood the terminal or Up-arrow history with raw file dumps.
fn split_attachments_from_user_prompt(raw: &str) -> (usize, &str) {
    let mut rest = raw;
    let mut files = 0usize;
    loop {
        if let Some(after_ledger) = rest.strip_prefix(RETAINED_LEDGER_BEGIN) {
            if let Some(end_idx) = after_ledger.find(RETAINED_LEDGER_END) {
                rest = after_ledger[end_idx + RETAINED_LEDGER_END.len()..]
                    .trim_start_matches(['\r', '\n']);
                continue;
            }
        }
        if let Some(after_src) = rest.strip_prefix("--- BEGIN SOURCE [") {
            if let Some(end_pos) = after_src.find("\n--- END SOURCE [") {
                let after_end = &after_src[end_pos + 1..];
                if let Some(close_pos) = after_end.find(" ---") {
                    files += 1;
                    rest = after_end[close_pos + 4..].trim_start_matches(['\r', '\n']);
                    continue;
                }
            }
        }
        if let Some(after_begin) = rest.strip_prefix("--- BEGIN FILE: ") {
            let Some(header_nl) = after_begin.find('\n') else {
                break;
            };
            let label_end = after_begin[..header_nl].trim_end_matches('\r');
            let end_with_label = label_end
                .strip_suffix(" ---")
                .map(|lbl| format!("--- END FILE: {lbl} ---"));

            if let Some(ref exact_end) = end_with_label {
                if let Some(pos) = after_begin.find(exact_end.as_str()) {
                    files += 1;
                    rest = after_begin[pos + exact_end.len()..].trim_start_matches(['\r', '\n']);
                    continue;
                }
            }
            if let Some(pos) = after_begin.find("--- END FILE ---") {
                files += 1;
                rest =
                    after_begin[pos + "--- END FILE ---".len()..].trim_start_matches(['\r', '\n']);
                continue;
            }
        }
        break;
    }
    (files, rest)
}
/// Formats resumed/in-RAM turns for clean terminal scrollback display.
fn render_resumed_scrollback(turns: &[TranscriptTurn], max_turns: Option<usize>) -> String {
    let non_sys: Vec<&TranscriptTurn> = turns.iter().filter(|t| t.role != "system").collect();
    if non_sys.is_empty() {
        return String::new();
    }
    let start = match max_turns {
        Some(n) if non_sys.len() > n => non_sys.len() - n,
        _ => 0,
    };

    let mut out = String::new();
    if start > 0 {
        out.push_str(&format!(
            "\x1b[2m--- [{} earlier message(s) omitted; run `/history all` to view full log] ---\x1b[0m\n\n",
            start
        ));
    } else {
        out.push_str("\x1b[2m--- Resumed Conversation History ---\x1b[0m\n\n");
    }

    for turn in &non_sys[start..] {
        match (turn.role.as_str(), turn.removed_from_context) {
            ("user", false) => {
                let (attached_count, clean_prompt) =
                    split_attachments_from_user_prompt(&turn.content);
                out.push_str(&format!("you> {clean_prompt}\n"));
                if attached_count > 0 {
                    out.push_str(&format!(
                        "\x1b[2m[colab] ({attached_count} attached file(s) restored in model context)\x1b[0m\n"
                    ));
                }
                out.push('\n');
            }
            ("user", true) => {
                let (_attached_count, clean_prompt) =
                    split_attachments_from_user_prompt(&turn.content);
                out.push_str(&format!(
                    "\x1b[2myou> {clean_prompt} [removed from model context]\x1b[0m\n\n"
                ));
            }
            ("assistant", false) => {
                out.push_str(&format!("model> {}\n\n", turn.content));
            }
            ("assistant", true) => {
                out.push_str(&format!(
                    "\x1b[2mmodel> {}\n[removed from model context]\x1b[0m\n\n",
                    turn.content
                ));
            }
            (other, _) => {
                out.push_str(&format!("{other}> {}\n\n", turn.content));
            }
        }
    }
    out.push_str("\x1b[2m--- End of Resumed History ---\x1b[0m\n");
    out
}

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

fn load_saved_thinking_mode() -> Option<ThinkingMode> {
    let store = crate::state::SettingsStore::new().ok()?;
    let settings = store.load();
    settings
        .chat_thinking
        .as_deref()
        .and_then(ThinkingMode::parse)
}

fn save_thinking_mode_to_profile(mode: ThinkingMode) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_thinking = Some(mode.as_str().to_string());
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn parse_web_mode_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "enable" | "enabled" => Some(true),
        "off" | "false" | "0" | "disable" | "disabled" => Some(false),
        _ => None,
    }
}

fn load_saved_web_mode() -> Option<bool> {
    let store = crate::state::SettingsStore::new().ok()?;
    store.load().chat_web
}

fn save_web_mode_to_profile(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_web = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn load_pad_preferences(config_override: Option<&Path>) -> (bool, bool) {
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

fn save_pad_auto_setting(enabled: bool, config_override: Option<&Path>) -> Result<PathBuf> {
    let _ = config_override;
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_pad_auto = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn parse_env_bool(name: &str) -> Option<bool> {
    let val = std::env::var(name).ok()?;
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

fn load_win_and_emoji_preferences() -> (bool, bool) {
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

fn load_win_timeout_preference() -> u64 {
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

fn save_win_timeout_setting(secs: u64) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_win_timeout_secs = Some(secs);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn load_dev_preferences(cli_dev: Option<&str>) -> (bool, bool) {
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

fn save_dev_mode_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_dev_mode = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn save_dev_root_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_dev_root = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn format_chat_help_overview() -> &'static str {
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

fn save_win_exec_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_win_exec = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn save_emoji_setting(enabled: bool) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_emoji = Some(enabled);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn parse_hops_value_token(tok: &str) -> Option<usize> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "0" | "unlimited" | "inf" | "infinite" | "off" | "none" | "unbounded" => Some(0),
        other => other.parse::<usize>().ok(),
    }
}

fn load_tool_hops_preference() -> usize {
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

fn save_tool_hops_setting(hops: usize) -> Result<PathBuf> {
    let store = crate::state::SettingsStore::new()?;
    store.update(|settings| {
        settings.chat_tool_hops = Some(hops);
        Ok(())
    })?;
    Ok(store.path().to_path_buf())
}

fn format_tool_hops_label(hops: usize) -> String {
    if hops == 0 {
        "unlimited".to_string()
    } else {
        hops.to_string()
    }
}

fn parse_hops_slash_args(tail: &str) -> Result<(Option<usize>, bool)> {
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

fn parse_toggle_slash_args(tail: &str, usage: &str) -> Result<(Option<bool>, bool)> {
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

fn parse_sse_chunk_filtered(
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
fn build_combined_tool_definitions(include_web: bool, include_pad: bool) -> Option<Value> {
    build_combined_tool_definitions_all(include_web, include_pad, false)
}

fn build_combined_tool_definitions_all(
    include_web: bool,
    include_pad: bool,
    include_win: bool,
) -> Option<Value> {
    build_combined_tool_definitions_ext(include_web, include_pad, include_win, false)
}

fn build_combined_tool_definitions_ext(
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
fn build_completion_wire_body(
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
fn build_completion_wire_body_with_pad(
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

fn build_completion_wire_body_with_tools(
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
fn build_completion_wire_body_with_tools_ext(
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
fn build_completion_request_body(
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

pub struct ChatOptions {
    pub identity: Option<String>,
    pub port: u16,
    pub remote_port: u16,
    pub system: Option<String>,
    pub prompt: Option<String>,
    pub max_tokens: i64,
    pub temperature: f64,
    pub preset_dir: Option<PathBuf>,
    pub no_preset: bool,
    pub max_attach_bytes: usize,
    pub resume: Option<String>,
    pub endpoint: Option<String>,
    pub think: Option<String>,
    pub web: Option<String>,
    pub dev: Option<String>,
    pub proxy_flags: ssh::ProxyForwardFlags,
}

#[derive(Clone, Debug, Default)]
struct TurnMetrics {
    cache_tokens: Option<u64>,
    prompt_eval_tokens: Option<u64>,
    prompt_tok_per_sec: Option<f64>,
    gen_tokens: Option<u64>,
    gen_tok_per_sec: Option<f64>,
    prompt_total_override: Option<u64>,
    total_tokens_override: Option<u64>,
    elapsed_secs: f64,
    emitted_chunks: u64,
    tool_hops_used: usize,
    prior_hops_gen_tokens: u64,
    prior_hops_gen_secs: f64,
}

impl TurnMetrics {
    fn ingest_sse_json(&mut self, val: &Value) {
        if let Some(t) = val.get("timings") {
            if let Some(c) = t.get("cache_n").and_then(Value::as_u64) {
                self.cache_tokens = Some(c);
            }
            if let Some(p) = t.get("prompt_n").and_then(Value::as_u64) {
                self.prompt_eval_tokens = Some(p);
            }
            if let Some(ps) = t.get("prompt_per_second").and_then(Value::as_f64) {
                if ps.is_finite() && ps > 0.0 {
                    self.prompt_tok_per_sec = Some(ps);
                }
            }
            if let Some(g) = t.get("predicted_n").and_then(Value::as_u64) {
                self.gen_tokens = Some(g);
            }
            if let Some(gs) = t.get("predicted_per_second").and_then(Value::as_f64) {
                if gs.is_finite() && gs > 0.0 {
                    self.gen_tok_per_sec = Some(gs);
                }
            }
        }

        if let Some(u) = val.get("usage") {
            if let Some(pt) = u.get("prompt_tokens").and_then(Value::as_u64) {
                self.prompt_total_override = Some(pt);
            }
            if let Some(ct) = u.get("completion_tokens").and_then(Value::as_u64) {
                if val.get("timings").is_none() || self.gen_tokens.is_none() {
                    self.gen_tokens = Some(ct);
                }
            }
            if let Some(tt) = u.get("total_tokens").and_then(Value::as_u64) {
                self.total_tokens_override = Some(tt);
            }
            if let Some(cached) = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
            {
                if val.get("timings").is_none() || self.cache_tokens.is_none() {
                    self.cache_tokens = Some(cached);
                }
            }
        }
    }

    fn commit_tool_hop(&mut self, hop_gen_secs: f64) {
        let hop_gen = self.last_hop_gen_tokens();
        self.prior_hops_gen_tokens = self.prior_hops_gen_tokens.saturating_add(hop_gen);
        if hop_gen_secs.is_finite() && hop_gen_secs > 0.0 {
            self.prior_hops_gen_secs += hop_gen_secs;
        }
        self.tool_hops_used += 1;
        self.gen_tokens = None;
        self.gen_tok_per_sec = None;
        self.emitted_chunks = 0;
    }

    fn finalize_elapsed(&mut self, last_hop_gen_secs: f64, fallback_turn_secs: f64) {
        let last_active = if last_hop_gen_secs.is_finite() && last_hop_gen_secs > 0.0 {
            last_hop_gen_secs
        } else {
            0.0
        };
        let active_total = self.prior_hops_gen_secs + last_active;
        self.elapsed_secs = if active_total > 0.0 {
            active_total
        } else {
            fallback_turn_secs
        };
    }

    fn last_hop_gen_tokens(&self) -> u64 {
        self.gen_tokens.unwrap_or(self.emitted_chunks)
    }

    fn total_gen_tokens(&self) -> u64 {
        self.prior_hops_gen_tokens
            .saturating_add(self.last_hop_gen_tokens())
    }

    fn prompt_tokens_only(&self) -> Option<u64> {
        if let (Some(c), Some(p)) = (self.cache_tokens, self.prompt_eval_tokens) {
            return Some(c + p);
        }
        self.prompt_total_override
    }

    fn current_context_tokens(&self, history_chars_fallback: usize) -> u64 {
        let gen = self.last_hop_gen_tokens();
        if let (Some(c), Some(p)) = (self.cache_tokens, self.prompt_eval_tokens) {
            return c + p + gen;
        }
        if let Some(tt) = self.total_tokens_override {
            return tt;
        }
        if let Some(pt) = self.prompt_total_override {
            return pt + gen;
        }
        history_chars_fallback.div_ceil(4) as u64
    }

    fn format_footer(&self, max_ctx: Option<u64>, history_chars_fallback: usize) -> String {
        let cur_ctx = self.current_context_tokens(history_chars_fallback);

        let (ctx_part, ansi_color) = match max_ctx.filter(|&m| m > 0) {
            Some(max) => {
                let pct = (cur_ctx as f64 / max as f64) * 100.0;
                let color = if pct >= 90.0 {
                    "\x1b[31m" // Red warning near KV saturation
                } else if pct >= 75.0 {
                    "\x1b[33m" // Yellow caution
                } else {
                    "\x1b[2m" // Subtle dim default
                };
                (
                    format!(
                        "ctx: {} / {} ({:.1}%)",
                        format_u64_commas(cur_ctx),
                        format_u64_commas(max),
                        pct
                    ),
                    color,
                )
            }
            None => (
                format!("ctx: ~{} tok", format_u64_commas(cur_ctx)),
                "\x1b[2m",
            ),
        };

        let cache_part = match (
            self.cache_tokens,
            self.prompt_eval_tokens,
            self.prompt_total_override,
        ) {
            (Some(c), Some(p), _) => {
                let speed = self
                    .prompt_tok_per_sec
                    .map(|s| format!(" @ {:.0} tok/s", s))
                    .unwrap_or_default();
                format!(
                    "cache: {} hit + {} new{}",
                    format_u64_commas(c),
                    format_u64_commas(p),
                    speed
                )
            }
            (Some(c), None, Some(pt)) => {
                let new_tok = pt.saturating_sub(c);
                format!(
                    "cache: {} hit + {} new",
                    format_u64_commas(c),
                    format_u64_commas(new_tok)
                )
            }
            (None, None, Some(pt)) => format!("prompt: {} tok", format_u64_commas(pt)),
            _ => String::new(),
        };

        let gen_count = self.total_gen_tokens();
        let gen_speed = if self.tool_hops_used > 0 {
            if self.elapsed_secs > 0.05 && gen_count > 0 {
                Some(gen_count as f64 / self.elapsed_secs)
            } else {
                self.gen_tok_per_sec
            }
        } else {
            self.gen_tok_per_sec.or_else(|| {
                if self.elapsed_secs > 0.05 && gen_count > 0 {
                    Some(gen_count as f64 / self.elapsed_secs)
                } else {
                    None
                }
            })
        };
        let hops_note = if self.tool_hops_used == 0 {
            String::new()
        } else if self.tool_hops_used == 1 {
            " (1 tool hop)".to_string()
        } else {
            format!(" ({} tool hops)", self.tool_hops_used)
        };
        let gen_part = match gen_speed {
            Some(s) => format!(
                "gen: {} tok{} @ {:.1} tok/s",
                format_u64_commas(gen_count),
                hops_note,
                s
            ),
            None => format!("gen: {} tok{}", format_u64_commas(gen_count), hops_note),
        };

        let mut parts = vec![ctx_part];
        if !cache_part.is_empty() {
            parts.push(cache_part);
        }
        parts.push(gen_part);

        format!("{ansi_color}[{}]\x1b[0m", parts.join(" | "))
    }
}

fn format_u64_commas(mut n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let mut groups = Vec::new();
    while n >= 1_000 {
        groups.push(format!("{:03}", n % 1_000));
        n /= 1_000;
    }
    groups.push(n.to_string());
    groups.reverse();
    groups.join(",")
}

fn parse_max_ctx_from_props_or_slots(val: &Value) -> Option<u64> {
    // 1. Direct `default_generation_settings.n_ctx` in llama-server `/props` (already per-slot n_ctx)
    if let Some(n_ctx) = val
        .pointer("/default_generation_settings/n_ctx")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
    {
        return Some(n_ctx);
    }
    // 2. Top-level `n_ctx` in `/props` (divide by `total_slots` if present)
    if let Some(n_ctx) = val.get("n_ctx").and_then(Value::as_u64).filter(|&n| n > 0) {
        let slots = val
            .get("total_slots")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);
        return Some(n_ctx / slots);
    }
    // 3. `/slots` array fallback (`[{ "n_ctx": 24576, ... }]`)
    if let Some(arr) = val.as_array() {
        if let Some(n_ctx) = arr
            .first()
            .and_then(|s| s.get("n_ctx"))
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
        {
            return Some(n_ctx);
        }
    }
    // 4. OpenAI `/v1/models` style `max_model_len` (vLLM / sglang fallback)
    if let Some(max_len) = val
        .pointer("/data/0/max_model_len")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
    {
        return Some(max_len);
    }
    None
}

async fn fetch_server_max_context(http: &Client, base_url: &str) -> Option<u64> {
    for endpoint in ["/props", "/slots", "/v1/models"] {
        let url = format!("{base_url}{endpoint}");
        if let Ok(resp) = http
            .get(&url)
            .timeout(Duration::from_millis(1200))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(ctx) = parse_max_ctx_from_props_or_slots(&val) {
                        return Some(ctx);
                    }
                }
            }
        }
    }
    None
}

const AUTO_TRIM_THRESHOLD_RATIO: f64 = 0.95;

#[derive(Clone, Debug)]
struct ContextStats {
    tokens_per_byte: f64,
    last_exact_context_tokens: Option<u64>,
    trimmed_messages_total: usize,
}

impl Default for ContextStats {
    fn default() -> Self {
        Self {
            // Code-heavy prompts average ~3.4 bytes/token (~0.294 tok/byte)
            tokens_per_byte: 1.0 / 3.4,
            last_exact_context_tokens: None,
            trimmed_messages_total: 0,
        }
    }
}

fn estimate_tool_schema_overhead_tokens(
    web_enabled: bool,
    pad_enabled: bool,
    win_enabled: bool,
    emoji_off_hint: bool,
) -> u64 {
    let mut tok = 0u64;
    if web_enabled {
        tok += 420;
    }
    if pad_enabled {
        tok += 520;
    }
    if win_enabled {
        tok += 240;
    }
    if emoji_off_hint {
        tok += 12;
    }
    tok
}

impl ContextStats {
    fn estimate_tokens(&self, bytes: usize) -> u64 {
        if bytes == 0 {
            return 0;
        }
        ((bytes as f64) * self.tokens_per_byte).ceil() as u64
    }

    fn estimate_message_tokens(&self, msg: &ChatMessage) -> u64 {
        // Account for ChatML / role framing overhead (~6 tokens per message)
        self.estimate_tokens(msg.content.len()) + 6
    }

    fn estimate_history_tokens(&self, history: &[ChatMessage]) -> u64 {
        history
            .iter()
            .map(|m| self.estimate_message_tokens(m))
            .sum()
    }

    #[allow(dead_code)]
    fn observe_turn(
        &mut self,
        history_after_reply: &[ChatMessage],
        reply_bytes: usize,
        metrics: &TurnMetrics,
        web_enabled: bool,
    ) {
        let overhead = estimate_tool_schema_overhead_tokens(web_enabled, false, false, false);
        self.observe_turn_with_overhead(history_after_reply, reply_bytes, metrics, overhead);
    }

    fn observe_turn_with_overhead(
        &mut self,
        history_after_reply: &[ChatMessage],
        reply_bytes: usize,
        metrics: &TurnMetrics,
        schema_overhead: u64,
    ) {
        // Multi-hop tool turns carry transient `role: "tool"` payloads in server timings that
        // are not stored in `history_after_reply`; skip ratio calibration on those turns.
        if metrics.tool_hops_used > 0 {
            self.last_exact_context_tokens = None;
            return;
        }

        if let Some(prompt_tok) = metrics.prompt_tokens_only().filter(|&p| p > 0) {
            let reply_est = self.estimate_tokens(reply_bytes) + 6;
            self.last_exact_context_tokens = Some(prompt_tok + reply_est);

            let prompt_slice_len = history_after_reply.len().saturating_sub(1);
            let prompt_bytes: usize = history_after_reply[..prompt_slice_len]
                .iter()
                .map(|m| m.content.len() + 16)
                .sum();
            let net_prompt_tok = prompt_tok.saturating_sub(schema_overhead);

            if prompt_bytes >= 512 && net_prompt_tok > 0 {
                let measured = (net_prompt_tok as f64) / (prompt_bytes as f64);
                let clamped = measured.clamp(0.18, 0.42);
                self.tokens_per_byte = (self.tokens_per_byte * 0.4) + (clamped * 0.6);
            }
        }
    }
}

/// Marks oldest non-removed non-system turns in the display transcript as `[removed from model context]`
/// whenever sliding-window auto-trim evicts `evicted_contents` from `history`.
fn mark_trimmed_in_transcript(
    transcript: &mut [TranscriptTurn],
    evicted_contents: &[(String, String)],
) {
    for (role, content) in evicted_contents {
        if let Some(turn) = transcript
            .iter_mut()
            .find(|t| !t.removed_from_context && t.role == *role && t.content == *content)
        {
            turn.removed_from_context = true;
        }
    }
}

/// Trims oldest non-system conversation turns in `history` when estimated usage + generation headroom
/// exceeds 95% of `max_ctx`. Never evicts index-0 `system` (preserving pinned KV prefix) or the latest user turn.
/// Returns `(evicted_role_content_pairs, estimated_tokens_after_trim, ceiling_tokens)`.
fn auto_trim_history_for_budget(
    history: &mut Vec<ChatMessage>,
    max_ctx: u64,
    requested_max_tokens: i64,
    stats: &mut ContextStats,
) -> (Vec<(String, String)>, u64, u64) {
    if max_ctx == 0 {
        return (Vec::new(), stats.estimate_history_tokens(history), 0);
    }

    let threshold_ceiling = ((max_ctx as f64) * AUTO_TRIM_THRESHOLD_RATIO).floor() as u64;
    // Reserve modest generation headroom so the reply itself does not trigger HTTP 400 mid-stream
    let default_headroom = (max_ctx / 12).clamp(256, 1024);
    let gen_headroom = if requested_max_tokens > 0 {
        (requested_max_tokens as u64).min(max_ctx / 4).max(128)
    } else {
        default_headroom
    };
    let prompt_budget = threshold_ceiling
        .saturating_sub(gen_headroom)
        .max(max_ctx / 2);

    let first_conv_idx = if history.first().map(|m| m.role.as_str()) == Some("system") {
        1usize
    } else {
        0usize
    };

    let mut evicted: Vec<(String, String)> = Vec::new();

    // Always keep at least the system prompt (if any) + the newest user message at the tail
    while history.len() > first_conv_idx + 1 {
        let est_now = stats.estimate_history_tokens(history);
        if est_now <= prompt_budget {
            break;
        }

        let removed_first = history.remove(first_conv_idx);
        let was_user = removed_first.role == "user";
        evicted.push((removed_first.role, removed_first.content));

        // Pop paired assistant response right behind the user message to keep user/assistant alternation valid
        if was_user
            && history.len() > first_conv_idx + 1
            && history[first_conv_idx].role == "assistant"
        {
            let removed_reply = history.remove(first_conv_idx);
            evicted.push((removed_reply.role, removed_reply.content));
        }
    }

    if !evicted.is_empty() {
        stats.trimmed_messages_total += evicted.len();
        stats.last_exact_context_tokens = None;
    }

    let final_est = stats.estimate_history_tokens(history);
    (evicted, final_est, threshold_ceiling)
}

fn render_ctx_report(
    history: &[ChatMessage],
    max_ctx: Option<u64>,
    pinned_dir: Option<&Path>,
    pinned_files: usize,
    pinned_bytes: usize,
    user_system: Option<&str>,
    stats: &ContextStats,
) -> String {
    let sys_override_bytes = user_system.map(str::len).unwrap_or(0);
    let pinned_est = stats.estimate_tokens(pinned_bytes);
    let sys_override_est = stats.estimate_tokens(sys_override_bytes);

    let conv_msgs: Vec<&ChatMessage> = history.iter().filter(|m| m.role != "system").collect();
    let user_turns = conv_msgs.iter().filter(|m| m.role == "user").count();
    let assistant_turns = conv_msgs.iter().filter(|m| m.role == "assistant").count();
    let conv_bytes: usize = conv_msgs.iter().map(|m| m.content.len()).sum();
    let conv_est: u64 = conv_msgs
        .iter()
        .map(|m| stats.estimate_message_tokens(m))
        .sum();

    let total_est = stats.estimate_history_tokens(history);
    let active_tok = stats.last_exact_context_tokens.unwrap_or(total_est);
    let exact_tag = if stats.last_exact_context_tokens.is_some() {
        "exact from server"
    } else {
        "calibrated estimate"
    };

    let mut out = String::new();
    out.push_str("[colab] Context Window Breakdown:\n");

    if let Some(max) = max_ctx.filter(|&m| m > 0) {
        let pct = ((active_tok as f64) / (max as f64)) * 100.0;
        let trim_at = ((max as f64) * AUTO_TRIM_THRESHOLD_RATIO).floor() as u64;
        let width = 24usize;
        let filled = (((pct / 100.0) * (width as f64)).round() as usize).min(width);
        let bar = format!(
            "[{}{}]",
            "#".repeat(filled),
            "-".repeat(width.saturating_sub(filled))
        );
        out.push_str(&format!(
            "  Usage:       {} {} / {} tok ({:.1}%, {})\n",
            bar,
            format_u64_commas(active_tok),
            format_u64_commas(max),
            pct,
            exact_tag
        ));
        out.push_str(&format!(
            "  Auto-trim:   95.0% ceiling ({} tok) | Evicted so far: {} msg(s)\n",
            format_u64_commas(trim_at),
            stats.trimmed_messages_total
        ));
    } else {
        out.push_str(&format!(
            "  Usage:       ~{} tok ({}; server max_ctx unknown)\n",
            format_u64_commas(active_tok),
            exact_tag
        ));
    }

    let pin_label = pinned_dir
        .map(|p| format!("{} ({} files)", p.display(), pinned_files))
        .unwrap_or_else(|| "none".to_string());
    out.push_str(&format!(
        "  Pinned KV:   ~{} tok ({} B) — {}\n",
        format_u64_commas(pinned_est),
        pinned_bytes,
        pin_label
    ));
    out.push_str(&format!(
        "  System msg:  ~{} tok ({} B)\n",
        format_u64_commas(sys_override_est),
        sys_override_bytes
    ));
    out.push_str(&format!(
        "  Chat turns:  ~{} tok ({} B across {} user + {} assistant msgs)",
        format_u64_commas(conv_est),
        conv_bytes,
        user_turns,
        assistant_turns
    ));
    out
}
enum StreamOutcome {
    Completed(String, TurnMetrics),
    EmptyCompletion(String, TurnMetrics),
    Aborted(String, TurnMetrics),
    Disconnected(String, String),
}

fn diagnose_empty_hop_completion(
    hop_reply: &str,
    hop_reasoning_chunks: u64,
    hop_finish_reason: Option<&str>,
    interactive_repl: bool,
) -> Option<String> {
    if !hop_reply.trim().is_empty() {
        return None;
    }
    let hit_length = hop_finish_reason == Some("length");
    if hop_reasoning_chunks > 0 {
        let cause = if hit_length {
            format!(
                "Token or context limit expired inside model reasoning ({hop_reasoning_chunks} reasoning chunk(s), 0 answer tokens, finish_reason=length)"
            )
        } else {
            format!(
                "Model emitted reasoning without final answer content ({hop_reasoning_chunks} reasoning chunk(s), 0 answer tokens, finish_reason={})",
                hop_finish_reason.unwrap_or("none")
            )
        };
        let hint = if interactive_repl {
            "Run `/think off` and `/retry`, or restart with a higher `--max-tokens` (or `--max-tokens -1`)."
        } else {
            "Re-run with `--think off` for direct output, or increase/omit `--max-tokens`."
        };
        return Some(format!("{cause}. {hint}"));
    }
    if hit_length {
        let hint = if interactive_repl {
            "Increase `--max-tokens` (or use `--max-tokens -1`) or run `/clear` to free context."
        } else {
            "Increase or omit `--max-tokens`."
        };
        return Some(format!(
            "Token or context limit reached before any answer tokens were generated (finish_reason=length). {hint}"
        ));
    }
    Some(format!(
        "Model returned an empty response (0 answer tokens, finish_reason={}).",
        hop_finish_reason.unwrap_or("none")
    ))
}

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

async fn is_endpoint_healthy(http: &Client, base_url: &str) -> bool {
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

fn read_explicit_paste_block(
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

fn handle_copy_command(arg: &str, shared: &Arc<Mutex<SharedClipboardState>>) {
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

fn handle_save_command(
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
pub async fn run_chat(
    opts: ChatOptions,
    session_name: Option<&str>,
    auth_provider: AuthProvider,
    config_override: Option<&Path>,
    workspace_root: &Path,
) -> Result<()> {
    run_chat_with_pad_kernel(
        opts,
        session_name,
        auth_provider,
        config_override,
        workspace_root,
        None,
    )
    .await
}

pub async fn run_chat_with_pad_kernel(
    opts: ChatOptions,
    session_name: Option<&str>,
    auth_provider: AuthProvider,
    config_override: Option<&Path>,
    workspace_root: &Path,
    pad_kernel: Option<crate::pad::PadKernelParams>,
) -> Result<()> {
    let http = Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(4)
        .pool_idle_timeout(Duration::from_secs(45))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(10))
        .build()?;

    #[allow(dead_code)]
    enum ActiveTunnelGuard {
        Legacy(PortForwardGuard),
        Multiplexed(ssh::MultiplexedTunnelGuard),
    }
    impl ActiveTunnelGuard {
        fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            match self {
                Self::Legacy(g) => g.try_wait(),
                Self::Multiplexed(g) => g.try_wait(),
            }
        }
    }
    fn spawn_chat_tunnel_guard(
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
    struct BridgeCleanupGuard(Option<String>);
    impl Drop for BridgeCleanupGuard {
        fn drop(&mut self) {
            if let Some(ref s) = self.0 {
                crate::pad::clear_local_pad_bridge_tunnel_endpoint(s);
            }
        }
    }
    let mut _tunnel_guard: Option<ActiveTunnelGuard> = None;
    let mut _bridge_cleanup = BridgeCleanupGuard(None);
    let mut multiplexed_pad_bridge: Option<crate::pad::PadTransport> = None;
    let mut active_local_pad_port: Option<u16> = None;
    let mut active_base_url = match opts.endpoint.as_deref() {
        Some(ep) => normalize_endpoint_base_url(ep)?,
        None => format!("http://127.0.0.1:{}", opts.port),
    };
    let mut using_custom_endpoint = opts.endpoint.is_some();

    if using_custom_endpoint {
        if is_endpoint_healthy(&http, &active_base_url).await {
            eprintln!("[colab] Connected directly to endpoint {active_base_url}.");
        } else {
            eprintln!(
                "[colab] Warning: {active_base_url} did not respond to /health or /v1/models yet (you can switch anytime via `/endpoint <host:port>`)."
            );
        }
    } else if is_endpoint_healthy(&http, &active_base_url).await {
        eprintln!(
            "[colab] Connected to existing local LLM endpoint on {}.",
            active_base_url
        );
    } else if let Some(sname) = session_name {
        if let Err(code) = ssh::resolve_pubkey(opts.identity.as_deref()) {
            bail!("Missing or unreadable SSH public key (exit code {code}).");
        }

        let local_pad_port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .unwrap_or_else(|_| opts.port.saturating_add(1));
        active_local_pad_port = Some(local_pad_port);
        let pad_token = crate::pad::load_or_generate_pad_bridge_token(sname);

        eprintln!(
            "[colab] Opening multiplexed SSH tunnel 127.0.0.1:{} (LLM) + 127.0.0.1:{} (pad) -> {} ...",
            opts.port, local_pad_port, sname
        );
        let proxy_cmd = ssh::build_proxy_command_line_ext(
            sname,
            opts.identity.as_deref(),
            "proxy",
            auth_provider,
            config_override,
            &opts.proxy_flags,
        )?;
        let mut guard = ssh::spawn_multiplexed_tunnel_ssh(
            &proxy_cmd,
            opts.identity.as_deref(),
            opts.port,
            opts.remote_port,
            local_pad_port,
            crate::pad::REMOTE_PAD_BRIDGE_PORT,
            "",
        )?;

        let mut ready = false;
        for _ in 0..60 {
            if let Some(status) = guard.try_wait()? {
                bail!(
                    "SSH tunnel exited prematurely ({status}). Verify an inference server is listening on 127.0.0.1:{} inside session '{sname}'.",
                    opts.remote_port
                );
            }
            if is_endpoint_healthy(&http, &active_base_url).await {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if !ready {
            bail!(
                "SSH tunnel opened, but {}/health did not become healthy within 30s on session '{sname}'.",
                active_base_url
            );
        }

        let pad_endpoint = format!("http://127.0.0.1:{local_pad_port}");
        let mut bridge_up =
            crate::pad::is_pad_bridge_healthy(&http, &pad_endpoint, &pad_token).await;
        if !bridge_up {
            drop(guard);
            tokio::time::sleep(Duration::from_millis(400)).await;
            let cmd_proxy = ssh::build_proxy_command_line_ext(
                sname,
                opts.identity.as_deref(),
                "cmd",
                auth_provider,
                config_override,
                &opts.proxy_flags,
            )?;
            let boot_cmd = crate::pad::build_remote_bridge_launch_cmd(
                crate::pad::REMOTE_PAD_BRIDGE_PORT,
                &pad_token,
            );
            let _ =
                ssh::bootstrap_remote_cmd_once(&cmd_proxy, opts.identity.as_deref(), &boot_cmd, 12)
                    .await;
            tokio::time::sleep(Duration::from_millis(350)).await;

            guard = ssh::spawn_multiplexed_tunnel_ssh(
                &proxy_cmd,
                opts.identity.as_deref(),
                opts.port,
                opts.remote_port,
                local_pad_port,
                crate::pad::REMOTE_PAD_BRIDGE_PORT,
                "",
            )?;
            for _ in 0..30 {
                if is_endpoint_healthy(&http, &active_base_url).await
                    && crate::pad::is_pad_bridge_healthy(&http, &pad_endpoint, &pad_token).await
                {
                    bridge_up = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        if bridge_up {
            crate::pad::save_local_pad_bridge_info(sname, &pad_endpoint, &pad_token);
            _bridge_cleanup = BridgeCleanupGuard(Some(sname.to_string()));
            multiplexed_pad_bridge = Some(crate::pad::PadTransport::Bridge {
                session_name: sname.to_string(),
                http: http.clone(),
                endpoint: pad_endpoint.clone(),
                token: pad_token.clone(),
            });
        }

        eprintln!(
            "[colab] Tunnel ready -> inference server healthy on {}{}.",
            active_base_url,
            if multiplexed_pad_bridge.is_some() {
                " (scratchpad mux active)"
            } else {
                ""
            }
        );
        _tunnel_guard = Some(ActiveTunnelGuard::Multiplexed(guard));
    } else if opts.resume.is_some() && opts.prompt.is_none() {
        eprintln!(
            "[colab] No active Colab session or local server on {} — loading resumed transcript offline. Run `/endpoint <host:port>` when your local fallback server is ready.",
            active_base_url
        );
    } else {
        bail!(
            "No LLM endpoint listening on 127.0.0.1:{} and no active Colab session found. Create a session with 'colab new', pass '--endpoint <host:port>', or start a local server.",
            opts.port
        );
    }

    let mut server_max_ctx = fetch_server_max_context(&http, &active_base_url).await;
    let mut thinking_mode = opts
        .think
        .as_deref()
        .and_then(ThinkingMode::parse)
        .or_else(load_saved_thinking_mode)
        .unwrap_or(ThinkingMode::On);
    let mut web_enabled = opts
        .web
        .as_deref()
        .and_then(parse_web_mode_flag)
        .or_else(load_saved_web_mode)
        .unwrap_or(false);

    // Load pinned preset directory (token-0 KV prefix cache)
    let active_preset_dir = if opts.no_preset {
        None
    } else {
        resolve_preset_dir(opts.preset_dir.as_deref(), workspace_root)
    };

    let (pinned_block, pinned_files, pinned_bytes) = if let Some(ref pdir) = active_preset_dir {
        let res = load_pinned_prefix_context(pdir, DEFAULT_PINNED_BUDGET_BYTES)?;
        if res.1 > 0 {
            eprintln!(
                "[colab] Pinned KV-prefix loaded: {} file(s), {} bytes (~{} tokens) from '{}'.",
                res.1,
                res.2,
                res.2.div_ceil(4),
                pdir.display()
            );
        }
        res
    } else {
        (String::new(), 0, 0)
    };

    // Purely in-RAM model context & display transcript (never touches disk)
    let attach_budget = if opts.max_attach_bytes == 0 {
        DEFAULT_ATTACH_BUDGET_BYTES
    } else {
        opts.max_attach_bytes
    };
    let mut history: Vec<ChatMessage> = Vec::new();
    let mut ctx_stats = ContextStats::default();
    let mut user_system_override = opts.system.clone();
    let mut resumed_turns: Vec<TranscriptTurn> = Vec::new();
    let mut resumed_messages: Vec<ChatMessage> = Vec::new();
    let mut resumed_sources: Vec<crate::browse::SourceEntry> = Vec::new();

    if let Some(ref resume_arg) = opts.resume {
        let tpath = resolve_transcript_path(workspace_root, Some(resume_arg));
        let raw_md = fs::read_to_string(&tpath).with_context(|| {
            format!(
                "Could not read transcript to resume at '{}'",
                tpath.display()
            )
        })?;
        let parsed = parse_resumable_transcript(&raw_md)?;
        if user_system_override.is_none() {
            user_system_override = parsed.user_system_override;
        }
        resumed_turns = parsed.transcript_turns;
        resumed_messages = parsed.active_messages;
        resumed_sources = parsed.sources;
        eprintln!(
            "[colab] Resumed transcript '{}': {} active context message(s) ({} total logged turns).",
            tpath.display(),
            resumed_messages.len(),
            resumed_turns.len()
        );
    }

    let shared_clip = Arc::new(Mutex::new(SharedClipboardState {
        workspace_root: workspace_root.to_path_buf(),
        user_system_override: user_system_override.clone(),
        ..Default::default()
    }));
    let (pad_autowarm_pref, mut pad_auto_enabled) = load_pad_preferences(config_override);
    let mut active_pad_transport: Option<crate::pad::PadTransport> = if let Some(mux) =
        multiplexed_pad_bridge
    {
        Some(mux)
    } else if !using_custom_endpoint {
        if let Some(sname) = session_name {
            if let Some(existing) = crate::pad::try_connect_existing_bridge(&http, sname).await {
                Some(existing)
            } else {
                pad_kernel
                    .clone()
                    .map(|params| crate::pad::PadTransport::Kernel {
                        session_name: sname.to_string(),
                        params,
                    })
            }
        } else {
            None
        }
    } else {
        None
    };

    if let Some(ref tx) = active_pad_transport {
        let _ = crate::pad::ensure_ctl_script(tx).await;
    }
    let (mut win_exec_enabled, mut emoji_enabled) = load_win_and_emoji_preferences();
    let (mut dev_mode_enabled, mut dev_root_enabled) = load_dev_preferences(opts.dev.as_deref());
    let mut configured_tool_hops = load_tool_hops_preference();
    let mut win_timeout_secs = load_win_timeout_preference();
    if let Ok(mut st) = shared_clip.lock() {
        st.pad_transport = active_pad_transport.clone();
        st.pad_auto_enabled = pad_auto_enabled && active_pad_transport.is_some();
        st.win_exec_enabled = win_exec_enabled;
        st.workspace_root = workspace_root.to_path_buf();
        st.emoji_enabled = emoji_enabled;
        st.configured_tool_hops = configured_tool_hops;
        st.win_timeout_secs = win_timeout_secs;
        st.dev_mode_enabled = dev_mode_enabled;
        st.dev_root_enabled = dev_root_enabled;
    }

    if pad_autowarm_pref && opts.prompt.is_none() {
        if let Some(bg_pad) = active_pad_transport.clone() {
            tokio::spawn(async move {
                let _ = crate::pad::trigger_autowarm(&bg_pad).await;
            });
        }
    }

    if let Some(combined_sys) =
        compose_system_message(&pinned_block, user_system_override.as_deref())
    {
        history.push(ChatMessage {
            role: "system".to_string(),
            content: combined_sys.clone(),
        });
        if let Ok(mut st) = shared_clip.lock() {
            st.transcript.push(TranscriptTurn {
                role: "system".to_string(),
                content: combined_sys,
                removed_from_context: false,
            });
        }
    }

    if !resumed_messages.is_empty() || !resumed_turns.is_empty() {
        history.extend(resumed_messages);
        if let Ok(mut st) = shared_clip.lock() {
            st.last_user_prompt = resumed_turns
                .iter()
                .rev()
                .find(|t| t.role == "user")
                .map(|t| t.content.clone());
            st.last_model_reply = resumed_turns
                .iter()
                .rev()
                .find(|t| t.role == "assistant")
                .map(|t| t.content.clone());
            st.transcript.extend(resumed_turns);
            st.last_saved_transcript_len = st.transcript.len();
            if !resumed_sources.is_empty() {
                st.source_ledger.restore_entries(resumed_sources);
                refresh_eviction_breadcrumbs(&mut history, &st.source_ledger);
            }
        }
    }
    if let Some(one_shot) = opts.prompt {
        let (at_ctx, count, bytes) = expand_at_mentions(&one_shot, workspace_root, attach_budget);
        if count > 0 {
            eprintln!("[colab] Attached {count} file(s) ({bytes} bytes) via @mentions.");
        }
        let rem_ctx = {
            let mut snap = shared_clip
                .lock()
                .map(|st| st.source_ledger.clone())
                .unwrap_or_default();
            let (rc_text, rc_cnt, _) = expand_remote_mentions(
                &one_shot,
                &http,
                &mut snap,
                attach_budget.saturating_sub(bytes),
            )
            .await;
            if rc_cnt > 0 {
                if let Ok(mut st) = shared_clip.lock() {
                    st.source_ledger = snap;
                }
            }
            rc_text
        };
        history.push(ChatMessage {
            role: "user".to_string(),
            content: format!("{at_ctx}{rem_ctx}{one_shot}"),
        });
        if let Some(max_c) = server_max_ctx {
            let (evicted, est_after, ceiling) =
                auto_trim_history_for_budget(&mut history, max_c, opts.max_tokens, &mut ctx_stats);
            if !evicted.is_empty() {
                if let Ok(mut st) = shared_clip.lock() {
                    mark_trimmed_in_transcript(&mut st.transcript, &evicted);
                    refresh_eviction_breadcrumbs(&mut history, &st.source_ledger);
                }
                eprintln!(
                    "\x1b[33m[colab] Context exceeded 95% ceiling ({} tok) — auto-trimmed {} oldest message(s) (pinned KV prefix preserved; now ~{} tok).\x1b[0m",
                    format_u64_commas(ceiling),
                    evicted.len(),
                    format_u64_commas(est_after)
                );
            }
        }
        let outcome = stream_completion(
            &http,
            &active_base_url,
            &history,
            opts.max_tokens,
            opts.temperature,
            thinking_mode,
            web_enabled,
            &shared_clip,
            false,
        )
        .await?;
        match outcome {
            StreamOutcome::Completed(ref reply, ref metrics) => {
                println!();
                let total_chars: usize =
                    history.iter().map(|m| m.content.len()).sum::<usize>() + reply.len();
                eprintln!("{}", metrics.format_footer(server_max_ctx, total_chars));
                return Ok(());
            }
            StreamOutcome::EmptyCompletion(reason, ref metrics) => {
                let total_chars: usize = history.iter().map(|m| m.content.len()).sum();
                eprintln!("{}", metrics.format_footer(server_max_ctx, total_chars));
                bail!("{reason}");
            }
            StreamOutcome::Disconnected(_partial, reason) => {
                println!();
                bail!("Inference stream disconnected before completion: {reason}");
            }
            StreamOutcome::Aborted(_partial, _metrics) => {
                eprintln!();
                bail!("Generation aborted via Ctrl+C.");
            }
        }
    }

    eprintln!(
        "[colab] Interactive LLM Chat (100% in-RAM history | thinking: {} | web: {} | pad: {} | win: {} | dev: {} | emoji: {}).\n\
         [colab] Context:  Max window: {} | Pinned prefix dir: {}\n\
         [colab] Mentions: Type @file, @folder, @gh:owner/repo, @crate:name, @docs:crate[::Item], @pypi:pkg, @npm:pkg, or @http(s)\n\
         [colab] Keys:     Enter=send | Shift+Enter / Alt+Enter / Ctrl+J / '\\'=newline | Ctrl+V=smart multi-line paste\n\
         [colab]           Alt+S=save transcript | Ctrl+A=copy draft | 2x Ctrl+A=copy all | Alt+C=copy code/reply | Ctrl+Shift+Del=clear | 2x Ctrl+C=exit\n\
         [colab] Commands: /pad [help|status|use|add|clone|init|run|push|pull|auto|win], /win [status|on|off|run|pull|push|timeout], /dev [status|on|off|root], /emoji [on|off], /hops [unlimited|<N>], /help, /ctx, /web [on|off] [--save], /sources, /note <S#> <0-3> [note], /think [on|hide|off] [--save], /history [n|all], /transcript [name], /resume [name], /endpoint [host:port], /retry, /save [--full] <path>, /pinned, /copy, /paste, /attach, /system, /clear, /exit (chain with ;, &&, ;;, or multi-line paste)\n",
        thinking_mode.as_str(),
        if web_enabled { "on" } else { "off" },
        match (&active_pad_transport, pad_auto_enabled) {
            (Some(crate::pad::PadTransport::Bridge { .. }), true) => "ready(mux)+auto",
            (Some(crate::pad::PadTransport::Bridge { .. }), false) => "ready(mux)",
            (Some(crate::pad::PadTransport::Kernel { .. }), true) => "ready(kernel)+auto",
            (Some(crate::pad::PadTransport::Kernel { .. }), false) => "ready(kernel)",
            (Some(_), true) => "ready+auto",
            (Some(_), false) => "ready",
            (None, _) => "offline",
        },
        if win_exec_enabled { "on" } else { "off" },
        match (dev_mode_enabled, dev_root_enabled) {
            (true, true) => "on+root",
            (true, false) => "on",
            (false, true) => "root",
            (false, false) => "off",
        },
        if emoji_enabled { "on" } else { "off" },
        server_max_ctx
            .map(|m| format!("{} tokens", format_u64_commas(m)))
            .unwrap_or_else(|| "auto (probing on turn 1)".to_string()),
        active_preset_dir
            .as_ref()
            .map(|p| format!("{} ({} files)", p.display(), pinned_files))
            .unwrap_or_else(|| "none (optional: .colab/context or --preset-dir)".to_string())
    );

    let mut pending_pasted_lines: std::collections::VecDeque<String> =
        std::collections::VecDeque::new();
    let mut rl: Editor<ChatHelper, DefaultHistory> =
        Editor::new().context("Failed initializing rustyline editor")?;
    rl.set_helper(Some(ChatHelper {
        workspace_root: workspace_root.to_path_buf(),
    }));

    rl.bind_sequence(
        KeyEvent(KeyCode::Enter, Modifiers::SHIFT),
        EventHandler::Simple(Cmd::Newline),
    );
    rl.bind_sequence(
        KeyEvent(KeyCode::Enter, Modifiers::ALT),
        EventHandler::Simple(Cmd::Newline),
    );
    rl.bind_sequence(KeyEvent::ctrl('j'), EventHandler::Simple(Cmd::Newline));
    rl.bind_sequence(
        KeyEvent(KeyCode::Enter, Modifiers::NONE),
        EventHandler::Conditional(Box::new(SmartEnterHandler)),
    );
    rl.bind_sequence(
        KeyEvent(KeyCode::Delete, Modifiers::CTRL | Modifiers::SHIFT),
        EventHandler::Simple(Cmd::Kill(Movement::WholeBuffer)),
    );
    rl.bind_sequence(
        KeyEvent(KeyCode::Delete, Modifiers::ALT),
        EventHandler::Simple(Cmd::Kill(Movement::WholeBuffer)),
    );
    rl.bind_sequence(
        KeyEvent::ctrl('a'),
        EventHandler::Conditional(Box::new(SmartCtrlAHandler {
            shared: Arc::clone(&shared_clip),
        })),
    );
    rl.bind_sequence(
        KeyEvent::alt('c'),
        EventHandler::Conditional(Box::new(SmartAltCHandler {
            shared: Arc::clone(&shared_clip),
        })),
    );
    rl.bind_sequence(
        KeyEvent::alt('s'),
        EventHandler::Conditional(Box::new(SmartAltSHandler {
            shared: Arc::clone(&shared_clip),
        })),
    );

    if opts.resume.is_some() {
        if let Ok(st) = shared_clip.lock() {
            for t in &st.transcript {
                if t.role == "user" {
                    let (_files, clean_prompt) = split_attachments_from_user_prompt(&t.content);
                    if !clean_prompt.trim().is_empty() {
                        let _ = rl.add_history_entry(clean_prompt);
                    }
                }
            }
            // Replay last 20 messages by default so screen shows clear chat context immediately
            let replay = render_resumed_scrollback(&st.transcript, Some(20));
            if !replay.is_empty() {
                println!("{replay}");
            }
        }
    }

    let mut pending_attachment = String::new();
    let mut last_ctrl_c: Option<Instant> = None;
    let mut last_failed_user_msg: Option<String> = None;
    let mut backend_offline = false;

    loop {
        let prompt_label = if pending_attachment.is_empty() {
            "you> ".to_string()
        } else {
            format!("you (+{}B attached)> ", pending_attachment.len())
        };

        let next_line = if let Some(q) = pending_pasted_lines.pop_front() {
            eprintln!("you> {q}");
            Ok(q)
        } else {
            rl.readline(&prompt_label)
        };
        match next_line {
            Ok(mut line) => {
                last_ctrl_c = None;

                if line.contains("\\\n") {
                    line = line.replace("\\\n", "\n");
                }

                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                if matches!(trimmed, "/exit" | "/quit") {
                    break;
                }
                if trimmed == "/web" || trimmed.starts_with("/web ") {
                    let _ = rl.add_history_entry(trimmed);
                    let rest = trimmed.strip_prefix("/web").unwrap_or("").trim();
                    if rest.is_empty() {
                        let saved_note = load_saved_web_mode()
                            .map(|b| {
                                format!("saved in settings.json: {}", if b { "on" } else { "off" })
                            })
                            .unwrap_or_else(|| {
                                "not saved in settings.json (default: off)".to_string()
                            });
                        eprintln!(
                            "[colab] Autonomous web/GitHub tools: {} ({})",
                            if web_enabled { "on" } else { "off" },
                            saved_note
                        );
                        eprintln!(
                            "[colab] Usage: /web <on|off> [--save]  (exposes gh_view, web_read, and web_search to --jinja / tool-capable endpoints)"
                        );
                        continue;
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
                    let target = match mode_token {
                        None => Some(web_enabled),
                        Some(m) => parse_web_mode_flag(m),
                    };
                    match target {
                        Some(enabled) => {
                            web_enabled = enabled;
                            let label = if web_enabled { "on" } else { "off" };
                            if save_flag {
                                match save_web_mode_to_profile(web_enabled) {
                                    Ok(p) => eprintln!(
                                        "[colab] Autonomous /web tools -> '{label}' (saved persistently to '{}').",
                                        p.display()
                                    ),
                                    Err(e) => eprintln!(
                                        "[colab] Autonomous /web tools -> '{label}' for this session, failed saving to settings.json: {e}"
                                    ),
                                }
                            } else {
                                eprintln!(
                                    "[colab] Autonomous /web tools -> '{label}' for this session (append `--save` to persist in ~/.config/colab-cli/settings.json)."
                                );
                            }
                        }
                        None => eprintln!("[colab] Usage: /web <on|off> [--save]"),
                    }
                    continue;
                }
                let mut _split_slash_head = String::new();
                let trimmed = if let Some((head, tail)) =
                    crate::pad::split_multiline_leading_slash_cmd(trimmed)
                {
                    pending_pasted_lines.push_front(tail);
                    _split_slash_head = head;
                    _split_slash_head.as_str()
                } else {
                    trimmed
                };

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
                        format_tool_hops_label(configured_tool_hops)
                    );
                        }
                        Ok((maybe_val, save)) => {
                            if let Some(v) = maybe_val {
                                configured_tool_hops = v;
                                if let Ok(mut st) = shared_clip.lock() {
                                    st.configured_tool_hops = configured_tool_hops;
                                }
                            }
                            let label = format_tool_hops_label(configured_tool_hops);
                            if save {
                                match save_tool_hops_setting(configured_tool_hops) {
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
                    continue;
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
                            emoji_enabled = enable.unwrap_or(!emoji_enabled);
                            if let Ok(mut st) = shared_clip.lock() {
                                st.emoji_enabled = emoji_enabled;
                            }
                            let desc = if emoji_enabled {
                                "on (emojis allowed)"
                            } else {
                                "off (all emojis filtered)"
                            };
                            if save {
                                match save_emoji_setting(emoji_enabled) {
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
                    continue;
                }

                if trimmed.eq_ignore_ascii_case("/help") || trimmed == "/?" {
                    eprintln!("{}", format_chat_help_overview());
                    continue;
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
                                    win_exec_enabled,
                                    win_timeout_secs
                                )
                            );
                        }
                        Ok(crate::pad::WinReplCommand::Toggle { enable, save }) => {
                            win_exec_enabled = enable.unwrap_or(!win_exec_enabled);
                            if let Ok(mut st) = shared_clip.lock() {
                                st.win_exec_enabled = win_exec_enabled;
                            }
                            if save {
                                match save_win_exec_setting(win_exec_enabled) {
                            Ok(p) => eprintln!(
                                "[win] Autonomous local Windows execution (.colab/pad) -> '{}' (saved to {}).",
                                if win_exec_enabled { "on" } else { "off" },
                                p.display()
                            ),
                            Err(e) => eprintln!("[win] Failed saving setting: {e}"),
                        }
                            } else {
                                eprintln!(
                            "[win] Autonomous local Windows execution (.colab/pad) -> '{}' for this session (append `--save` to persist).",
                            if win_exec_enabled { "on" } else { "off" }
                        );
                            }
                        }
                        Ok(crate::pad::WinReplCommand::Timeout { secs, save }) => {
                            if let Some(s) = secs {
                                win_timeout_secs = s;
                                if let Ok(mut st) = shared_clip.lock() {
                                    st.win_timeout_secs = win_timeout_secs;
                                }
                            }
                            if save {
                                match save_win_timeout_setting(win_timeout_secs) {
                                    Ok(p) => eprintln!(
                                        "[win] Default win_exec timeout -> {}s (saved to {}).",
                                        win_timeout_secs,
                                        p.display()
                                    ),
                                    Err(e) => eprintln!("[win] Failed saving win timeout: {e}"),
                                }
                            } else if secs.is_some() {
                                eprintln!(
                            "[win] Default win_exec timeout -> {}s for this session (append `--save` to persist).",
                            win_timeout_secs
                        );
                            } else {
                                eprintln!(
                            "[win] Current win_exec timeout: {}s (use `/win timeout <10..1800> [--save]`).",
                            win_timeout_secs
                        );
                            }
                        }
                        Ok(crate::pad::WinReplCommand::Pull {
                            remote_sub,
                            local_dst,
                        }) => {
                            if let Some(ref tx) = active_pad_transport {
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
                                eprintln!(
                                    "[win] Remote scratchpad transport is offline; cannot pull."
                                );
                                pending_pasted_lines.clear();
                            }
                        }
                        Ok(crate::pad::WinReplCommand::Push { sub }) => {
                            if let Some(ref tx) = active_pad_transport {
                                let base_pad = workspace_root.join(".colab").join("pad");
                                let scan_dir = match sub.as_deref() {
                                    Some(raw_s) => {
                                        match crate::pad::validate_safe_rel_path(raw_s) {
                                            Ok(clean) if !clean.is_empty() => base_pad.join(
                                                clean.replace('/', std::path::MAIN_SEPARATOR_STR),
                                            ),
                                            Ok(_) => base_pad.clone(),
                                            Err(e) => {
                                                eprintln!("[win] Invalid subpath: {e}");
                                                pending_pasted_lines.clear();
                                                continue;
                                            }
                                        }
                                    }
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
                                eprintln!(
                                    "[win] Remote scratchpad transport is offline; cannot push."
                                );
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
                                "timeout_secs": timeout_secs.unwrap_or(win_timeout_secs),
                            })
                            .to_string();
                            let (report, summary, exit_code) =
                                crate::pad::execute_win_tool_detailed(
                                    active_pad_transport.as_ref(),
                                    workspace_root,
                                    &payload,
                                    win_timeout_secs,
                                    root_mode || dev_root_enabled,
                                )
                                .await;
                            eprintln!("[win] {summary}\n{report}");
                            if exit_code != Some(0) {
                                pending_pasted_lines.clear();
                            }
                        }
                    }
                    continue;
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
                                let msg =
                                    crate::update::execute_chat_update_command(cmd, &store).await;
                                eprintln!("{msg}");
                            }
                            Err(e) => {
                                eprintln!("[update] Could not open settings store: {e}");
                                pending_pasted_lines.clear();
                            }
                        },
                    }
                    continue;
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
                        if dev_mode_enabled { "on" } else { "off" },
                        if dev_root_enabled { "on" } else { "off" },
                        format_tool_hops_label(configured_tool_hops),
                        active_base_url,
                        tx_label,
                        active_local_pad_port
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
                            dev_mode_enabled = enable.unwrap_or(!dev_mode_enabled);
                            if let Ok(mut st) = shared_clip.lock() {
                                st.dev_mode_enabled = dev_mode_enabled;
                            }
                            let label = if dev_mode_enabled { "on" } else { "off" };
                            if save {
                                match save_dev_mode_setting(dev_mode_enabled) {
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
                            dev_root_enabled = enable.unwrap_or(!dev_root_enabled);
                            if let Ok(mut st) = shared_clip.lock() {
                                st.dev_root_enabled = dev_root_enabled;
                            }
                            let label = if dev_root_enabled { "on" } else { "off" };
                            if save {
                                match save_dev_root_setting(dev_root_enabled) {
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
                    continue;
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
                            win_exec_enabled = enable.unwrap_or(!win_exec_enabled);
                            if let Ok(mut st) = shared_clip.lock() {
                                st.win_exec_enabled = win_exec_enabled;
                            }
                            if save {
                                match save_win_exec_setting(win_exec_enabled) {
                            Ok(p) => eprintln!(
                                "[win] Autonomous local Windows execution (.colab/pad) -> '{}' (saved to {}).",
                                if win_exec_enabled { "on" } else { "off" },
                                p.display()
                            ),
                            Err(e) => eprintln!("[win] Failed saving setting: {e}"),
                        }
                            } else {
                                eprintln!(
                            "[win] Autonomous local Windows execution (.colab/pad) -> '{}' for this session (append `--save` to persist).",
                            if win_exec_enabled { "on" } else { "off" }
                        );
                            }
                        }
                        Ok(crate::pad::PadReplCommand::Auto { enable, save }) => {
                            if active_pad_transport.is_none() {
                                eprintln!(
                            "[pad] Scratchpad requires an active Colab session (currently connected to a standalone local endpoint)."
                        );
                                pending_pasted_lines.clear();
                            } else {
                                let next_val = enable.unwrap_or(!pad_auto_enabled);
                                pad_auto_enabled = next_val;
                                if let Ok(mut st) = shared_clip.lock() {
                                    st.pad_auto_enabled = pad_auto_enabled;
                                }
                                if save {
                                    match save_pad_auto_setting(pad_auto_enabled, config_override) {
                                        Ok(p) => eprintln!(
                                    "[pad] Autonomous LLM scratchpad tools -> '{}' (saved to {}).",
                                    if pad_auto_enabled { "on" } else { "off" },
                                    p.display()
                                ),
                                        Err(e) => eprintln!("[pad] Failed saving setting: {e}"),
                                    }
                                } else {
                                    eprintln!(
                                "[pad] Autonomous LLM scratchpad tools -> '{}' for this session (append `--save` to persist).",
                                if pad_auto_enabled { "on" } else { "off" }
                            );
                                }
                            }
                        }
                        Ok(other_cmd) => {
                            if let Some(ref pad_tx) = active_pad_transport {
                                if let Err(e) = crate::pad::execute_pad_repl_command(
                                    &other_cmd,
                                    pad_tx,
                                    workspace_root,
                                )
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
                    continue;
                }
                if trimmed == "/sources" {
                    let _ = rl.add_history_entry(trimmed);
                    if let Ok(st) = shared_clip.lock() {
                        eprintln!("{}", st.source_ledger.format_sources_report());
                    }
                    continue;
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
                    continue;
                }
                if trimmed == "/think" || trimmed.starts_with("/think ") {
                    let _ = rl.add_history_entry(trimmed);
                    let rest = trimmed.strip_prefix("/think").unwrap_or("").trim();
                    if rest.is_empty() {
                        let saved_note = load_saved_thinking_mode()
                            .map(|m| format!("saved in settings.json: {}", m.as_str()))
                            .unwrap_or_else(|| {
                                "not saved in settings.json (default: on)".to_string()
                            });
                        eprintln!(
                            "[colab] Active thinking mode: {} ({})",
                            thinking_mode.as_str(),
                            saved_note
                        );
                        eprintln!(
                            "[colab] Usage: /think <on|hide|off> [--save]  (on = dim live reasoning, hide = compact counter, off = skip model thinking)"
                        );
                        continue;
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
                        None => Some(thinking_mode),
                        Some(m) => ThinkingMode::parse(m),
                    };
                    match target_mode {
                        Some(new_mode) => {
                            thinking_mode = new_mode;
                            if save_flag {
                                match save_thinking_mode_to_profile(thinking_mode) {
                                    Ok(p) => eprintln!(
                                        "[colab] Thinking mode -> '{}' (saved persistently to '{}').",
                                        thinking_mode.as_str(),
                                        p.display()
                                    ),
                                    Err(e) => eprintln!(
                                        "[colab] Thinking mode -> '{}' for this session, failed saving to settings.json: {e}",
                                        thinking_mode.as_str()
                                    ),
                                }
                            } else {
                                eprintln!(
                                    "[colab] Thinking mode -> '{}' for this session (append `--save` to persist in ~/.config/colab-cli/settings.json).",
                                    thinking_mode.as_str()
                                );
                            }
                        }
                        None => eprintln!(
                            "[colab] Invalid thinking mode. Usage: /think <on|hide|off> [--save]"
                        ),
                    }
                    continue;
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
                                continue;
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
                    continue;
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
                    continue;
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
                                user_system_override = parsed.user_system_override;
                            }
                            history.clear();
                            let combined = compose_system_message(
                                &pinned_block,
                                user_system_override.as_deref(),
                            );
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
                            last_failed_user_msg = None;

                            if let Ok(mut st) = shared_clip.lock() {
                                st.user_system_override = user_system_override.clone();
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
                                refresh_eviction_breadcrumbs(&mut history, &st.source_ledger);
                            }
                            if let Ok(st) = shared_clip.lock() {
                                for t in &st.transcript {
                                    if t.role == "user" {
                                        let (_f, clean_p) =
                                            split_attachments_from_user_prompt(&t.content);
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
                    continue;
                }
                if trimmed == "/endpoint" || trimmed.starts_with("/endpoint ") {
                    let _ = rl.add_history_entry(trimmed);
                    let arg = trimmed.strip_prefix("/endpoint").unwrap_or("").trim();
                    if arg.is_empty() {
                        let healthy = is_endpoint_healthy(&http, &active_base_url).await;
                        eprintln!(
                            "[colab] Active endpoint: {} ({}) | Max context: {}",
                            active_base_url,
                            if healthy { "healthy" } else { "unreachable" },
                            server_max_ctx
                                .map(|m| format!("{} tok", format_u64_commas(m)))
                                .unwrap_or_else(|| "unknown".to_string())
                        );
                        eprintln!("[colab] Usage: /endpoint <host:port | http://host:port> (hot-swaps inference server while keeping all in-RAM history)");
                        continue;
                    }
                    match normalize_endpoint_base_url(arg) {
                        Ok(new_url) => {
                            _tunnel_guard = None;
                            active_local_pad_port = None;
                            if matches!(
                                active_pad_transport,
                                Some(crate::pad::PadTransport::Bridge { .. })
                            ) {
                                active_pad_transport = match (session_name, pad_kernel.clone()) {
                                    (Some(sn), Some(params)) => {
                                        if let Some(existing) =
                                            crate::pad::try_connect_existing_bridge(&http, sn).await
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
                                    st.pad_transport = active_pad_transport.clone();
                                    st.pad_auto_enabled =
                                        pad_auto_enabled && active_pad_transport.is_some();
                                }
                            }
                            using_custom_endpoint = true;
                            active_base_url = new_url;
                            let healthy = is_endpoint_healthy(&http, &active_base_url).await;
                            server_max_ctx =
                                fetch_server_max_context(&http, &active_base_url).await;
                            ctx_stats.last_exact_context_tokens = None;
                            if healthy {
                                backend_offline = false;
                                eprintln!(
                                    "[colab] Hot-swapped endpoint -> {} (healthy | max window: {} | {} in-RAM message(s) carried over).",
                                    active_base_url,
                                    server_max_ctx
                                        .map(|m| format!("{} tok", format_u64_commas(m)))
                                        .unwrap_or_else(|| "auto".to_string()),
                                    history.len()
                                );
                                if last_failed_user_msg.is_some() {
                                    eprintln!("[colab] Tip: Type `/retry` to re-send your last interrupted prompt on this endpoint.");
                                }
                            } else {
                                backend_offline = true;
                                eprintln!(
                                    "[colab] Switched endpoint -> {}, but /health and /v1/models did not respond yet.",
                                    active_base_url
                                );
                            }
                        }
                        Err(e) => eprintln!("[colab] {e}"),
                    }
                    continue;
                }
                if matches!(trimmed, "/ctx" | "/context") {
                    let _ = rl.add_history_entry(trimmed);
                    if server_max_ctx.is_none() {
                        server_max_ctx = fetch_server_max_context(&http, &active_base_url).await;
                    }
                    let report = render_ctx_report(
                        &history,
                        server_max_ctx,
                        active_preset_dir.as_deref(),
                        pinned_files,
                        pinned_bytes,
                        user_system_override.as_deref(),
                        &ctx_stats,
                    );
                    eprintln!("{report}");
                    continue;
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
                    continue;
                }
                if matches!(trimmed, "/clear" | "/reset") {
                    let _ = rl.add_history_entry(trimmed);
                    history.retain(|m| m.role == "system");
                    pending_attachment.clear();
                    last_failed_user_msg = None;
                    if let Ok(mut st) = shared_clip.lock() {
                        st.transcript.retain(|t| t.role == "system");
                        st.last_model_reply = None;
                        st.last_user_prompt = None;
                        st.source_ledger.clear();
                    }
                    ctx_stats.last_exact_context_tokens = None;
                    eprintln!(
                        "[colab] Cleared in-RAM conversation turns (pinned KV prefix preserved)."
                    );
                    continue;
                }
                if trimmed == "/copy" || trimmed.starts_with("/copy ") {
                    let _ = rl.add_history_entry(trimmed);
                    let arg = trimmed.strip_prefix("/copy").unwrap_or("").trim();
                    handle_copy_command(arg, &shared_clip);
                    continue;
                }
                if trimmed == "/save" || trimmed.starts_with("/save ") {
                    let _ = rl.add_history_entry(trimmed);
                    let arg = trimmed.strip_prefix("/save").unwrap_or("").trim();
                    handle_save_command(arg, workspace_root, &shared_clip);
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("/system ") {
                    let _ = rl.add_history_entry(trimmed);
                    let sys_text = rest.trim().to_string();
                    user_system_override = if sys_text.is_empty() {
                        None
                    } else {
                        Some(sys_text)
                    };
                    history.retain(|m| m.role != "system");
                    let combined =
                        compose_system_message(&pinned_block, user_system_override.as_deref());
                    if let Ok(mut st) = shared_clip.lock() {
                        st.user_system_override = user_system_override.clone();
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
                    eprintln!(
                        "[colab] Updated in-RAM system prompt (pinned KV prefix preserved at index 0)."
                    );
                    continue;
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
                        Err(e) => eprintln!(
                            "[colab] Could not attach '{}': {e}",
                            candidate.display()
                        ),
                    }
                    continue;
                }

                let full_user_msg = if trimmed == "/retry" {
                    let _ = rl.add_history_entry(trimmed);
                    match last_failed_user_msg.take() {
                        Some(prev_msg) => {
                            eprintln!(
                                "[colab] Retrying last interrupted prompt ({} bytes) on {} ...",
                                prev_msg.len(),
                                active_base_url
                            );
                            prev_msg
                        }
                        None => {
                            eprintln!("[colab] No interrupted or failed prompt to retry.");
                            continue;
                        }
                    }
                } else {
                    let user_body = if trimmed == "/paste" || trimmed.starts_with("/paste ") {
                        let first = trimmed
                            .strip_prefix("/paste")
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        match read_explicit_paste_block(&mut rl, first)? {
                            Some(block) => block,
                            None => continue,
                        }
                    } else {
                        line
                    };

                    let _ = rl.add_history_entry(&user_body);
                    if let Ok(mut st) = shared_clip.lock() {
                        st.last_user_prompt = Some(user_body.clone());
                    }

                    let (at_context, at_count, at_bytes) =
                        expand_at_mentions(&user_body, workspace_root, attach_budget);
                    if at_count > 0 {
                        eprintln!(
                            "[colab] Attached {} file(s) ({} bytes) from @mentions.",
                            at_count, at_bytes
                        );
                    }

                    let rem_budget = attach_budget.saturating_sub(at_bytes);
                    let remote_context = {
                        let mut ledger_snapshot = shared_clip
                            .lock()
                            .map(|st| st.source_ledger.clone())
                            .unwrap_or_default();
                        let (r_ctx, r_count, _r_bytes) = expand_remote_mentions(
                            &user_body,
                            &http,
                            &mut ledger_snapshot,
                            rem_budget,
                        )
                        .await;
                        if r_count > 0 {
                            if let Ok(mut st) = shared_clip.lock() {
                                st.source_ledger = ledger_snapshot;
                            }
                        }
                        r_ctx
                    };

                    let mut composed = String::new();
                    if !pending_attachment.is_empty() {
                        composed.push_str(&std::mem::take(&mut pending_attachment));
                    }
                    if !at_context.is_empty() {
                        composed.push_str(&at_context);
                    }
                    if !remote_context.is_empty() {
                        composed.push_str(&remote_context);
                    }
                    composed.push_str(&user_body);
                    composed
                };

                history.push(ChatMessage {
                    role: "user".to_string(),
                    content: full_user_msg.clone(),
                });

                if server_max_ctx.is_none() {
                    server_max_ctx = fetch_server_max_context(&http, &active_base_url).await;
                }
                if let Some(max_c) = server_max_ctx {
                    let (evicted, est_after, ceiling) = auto_trim_history_for_budget(
                        &mut history,
                        max_c,
                        opts.max_tokens,
                        &mut ctx_stats,
                    );
                    if !evicted.is_empty() {
                        if let Ok(mut st) = shared_clip.lock() {
                            mark_trimmed_in_transcript(&mut st.transcript, &evicted);
                            refresh_eviction_breadcrumbs(&mut history, &st.source_ledger);
                        }
                        eprintln!(
                            "\x1b[33m[colab] Context exceeded 95% ceiling ({} tok) — auto-trimmed {} oldest message(s) (pinned KV prefix preserved; now ~{} tok).\x1b[0m",
                            format_u64_commas(ceiling),
                            evicted.len(),
                            format_u64_commas(est_after)
                        );
                    }
                }

                if !using_custom_endpoint {
                    if let Some(ref mut guard) = _tunnel_guard {
                        if let Ok(Some(_)) = guard.try_wait() {
                            if let Some(sname) = session_name {
                                eprintln!(
                                    "[colab] SSH tunnel dropped — reconnecting to '{sname}'..."
                                );
                                if let Ok(proxy_cmd) = ssh::build_proxy_command_line_ext(
                                    sname,
                                    opts.identity.as_deref(),
                                    "proxy",
                                    auth_provider,
                                    config_override,
                                    &opts.proxy_flags,
                                ) {
                                    if let Ok(mut new_guard) = spawn_chat_tunnel_guard(
                                        &proxy_cmd,
                                        opts.identity.as_deref(),
                                        opts.port,
                                        opts.remote_port,
                                        active_local_pad_port,
                                    ) {
                                        for _ in 0..30 {
                                            if new_guard.try_wait().ok().flatten().is_some() {
                                                break;
                                            }
                                            if is_endpoint_healthy(&http, &active_base_url).await {
                                                break;
                                            }
                                            tokio::time::sleep(Duration::from_millis(300)).await;
                                        }
                                        _tunnel_guard = Some(new_guard);
                                    }
                                }
                            }
                        }
                    }
                }

                println!();
                io::stdout().flush()?;

                match stream_completion(
                    &http,
                    &active_base_url,
                    &history,
                    opts.max_tokens,
                    opts.temperature,
                    thinking_mode,
                    web_enabled,
                    &shared_clip,
                    true,
                )
                .await
                {
                    Ok(StreamOutcome::Completed(reply, metrics)) => {
                        backend_offline = false;
                        last_failed_user_msg = None;
                        if server_max_ctx.is_none() {
                            server_max_ctx =
                                fetch_server_max_context(&http, &active_base_url).await;
                        }
                        let reply_bytes = reply.len();
                        history.push(ChatMessage {
                            role: "assistant".to_string(),
                            content: reply.clone(),
                        });
                        let pad_active = pad_auto_enabled && active_pad_transport.is_some();
                        let schema_overhead = estimate_tool_schema_overhead_tokens(
                            web_enabled,
                            pad_active,
                            win_exec_enabled,
                            !emoji_enabled,
                        );
                        ctx_stats.observe_turn_with_overhead(
                            &history,
                            reply_bytes,
                            &metrics,
                            schema_overhead,
                        );
                        let total_chars: usize = history.iter().map(|m| m.content.len()).sum();
                        println!();
                        eprintln!("{}\n", metrics.format_footer(server_max_ctx, total_chars));
                        if let Ok(mut st) = shared_clip.lock() {
                            let _ = st.source_ledger.ingest_inline_markers(&reply);
                            st.last_model_reply = Some(reply.clone());
                            st.transcript.push(TranscriptTurn {
                                role: "user".to_string(),
                                content: full_user_msg,
                                removed_from_context: false,
                            });
                            st.transcript.push(TranscriptTurn {
                                role: "assistant".to_string(),
                                content: reply,
                                removed_from_context: false,
                            });
                        }
                    }
                    Ok(StreamOutcome::EmptyCompletion(reason, metrics)) => {
                        backend_offline = false;
                        history.pop();
                        last_failed_user_msg = Some(full_user_msg.clone());
                        if server_max_ctx.is_none() {
                            server_max_ctx =
                                fetch_server_max_context(&http, &active_base_url).await;
                        }
                        let total_chars: usize = history.iter().map(|m| m.content.len()).sum();
                        eprintln!(
                            "\x1b[33m[colab] {reason} Active context rolled back cleanly.\x1b[0m"
                        );
                        eprintln!("{}\n", metrics.format_footer(server_max_ctx, total_chars));
                        if let Ok(mut st) = shared_clip.lock() {
                            st.transcript.push(TranscriptTurn {
                                role: "user".to_string(),
                                content: full_user_msg,
                                removed_from_context: true,
                            });
                        }
                    }
                    Ok(StreamOutcome::Aborted(partial, _metrics)) => {
                        history.pop();
                        if !pending_pasted_lines.is_empty() {
                            pending_pasted_lines.clear();
                            eprintln!("[colab] Cancelled remaining queued command(s).");
                        }
                        eprintln!(
                            "\n\x1b[33m[removed from model context — aborted via Ctrl+C]\x1b[0m\n"
                        );
                        if let Ok(mut st) = shared_clip.lock() {
                            if !partial.trim().is_empty() {
                                st.last_model_reply = Some(partial.clone());
                            }
                            st.transcript.push(TranscriptTurn {
                                role: "user".to_string(),
                                content: full_user_msg,
                                removed_from_context: true,
                            });
                            st.transcript.push(TranscriptTurn {
                                role: "assistant".to_string(),
                                content: partial,
                                removed_from_context: true,
                            });
                        }
                    }
                    Ok(StreamOutcome::Disconnected(partial, reason)) => {
                        history.pop();
                        pending_pasted_lines.clear();
                        backend_offline = true;
                        last_failed_user_msg = Some(full_user_msg.clone());
                        eprintln!(
                            "\n\x1b[31m[colab] Stream interrupted ({reason}). Partial output preserved in transcript; active context rolled back cleanly.\x1b[0m"
                        );
                        eprintln!(
                            "\x1b[33m[colab] Failover options: press Alt+S to save transcript, run `/endpoint <host:port>` to hot-swap to a local server, and type `/retry`.\x1b[0m\n"
                        );
                        if let Ok(mut st) = shared_clip.lock() {
                            if !partial.trim().is_empty() {
                                st.last_model_reply = Some(partial.clone());
                            }
                            st.transcript.push(TranscriptTurn {
                                role: "user".to_string(),
                                content: full_user_msg,
                                removed_from_context: true,
                            });
                            if !partial.is_empty() {
                                st.transcript.push(TranscriptTurn {
                                    role: "assistant".to_string(),
                                    content: format!("{partial}\n\n[stream interrupted: {reason}]"),
                                    removed_from_context: true,
                                });
                            }
                        }
                    }
                    Err(e) => {
                        history.pop();
                        backend_offline = true;
                        last_failed_user_msg = Some(full_user_msg);
                        eprintln!(
                            "\n\x1b[31m[colab] Inference error on {active_base_url}: {e}\x1b[0m"
                        );
                        eprintln!(
                            "\x1b[33m[colab] Your in-RAM conversation is intact — press Alt+S to save, or run `/endpoint <host:port>` to hot-swap to a local server and `/retry`.\x1b[0m\n"
                        );
                    }
                }
            }
            Err(rustyline::error::ReadlineError::Interrupted) => {
                let now = Instant::now();
                if let Some(prev) = last_ctrl_c {
                    if now.duration_since(prev) <= Duration::from_millis(1500) {
                        eprintln!("[colab] Exiting chat (RAM history cleared).");
                        break;
                    }
                }
                last_ctrl_c = Some(now);
                eprintln!("^C (press Ctrl+C again within 1.5s to exit, or keep typing)");
            }
            Err(rustyline::error::ReadlineError::Eof) => {
                break;
            }
            Err(e) => {
                bail!("Readline error: {e}");
            }
        }
    }

    if backend_offline && io::stdin().is_terminal() {
        if let Ok(mut st) = shared_clip.lock() {
            let has_unsaved = st.transcript.iter().any(|t| t.role != "system")
                && st.transcript.len() > st.last_saved_transcript_len;
            if has_unsaved {
                eprint!(
                    "[colab] Endpoint is offline and you have unsaved in-RAM turns. Save to .colab/transcripts/latest.md before exiting? [Y/n]: "
                );
                let _ = io::stderr().flush();
                let mut ans = String::new();
                if io::stdin().read_line(&mut ans).is_ok() {
                    let t = ans.trim().to_ascii_lowercase();
                    if t.is_empty() || t == "y" || t == "yes" {
                        match save_transcript_from_shared(&mut st, None) {
                            Ok((dst, turns, _)) => eprintln!(
                                "[colab] Emergency transcript saved ({} msg(s)) -> {}",
                                turns,
                                dst.display()
                            ),
                            Err(e) => eprintln!("[colab] Failed saving transcript: {e}"),
                        }
                    }
                }
            }
        }
    }

    history.clear();
    if let Ok(mut st) = shared_clip.lock() {
        st.transcript.clear();
        st.last_model_reply = None;
        st.last_user_prompt = None;
    }
    Ok(())
}

const UNLIMITED_TOOL_HOPS: usize = 64;
const MAX_TRANSIENT_TOOL_WIRE_BYTES: usize = 384 * 1024;
const MAX_SSE_LINE_BUFFER_BYTES: usize = 8 * 1024 * 1024;
#[allow(dead_code)]
const MAX_WEB_TOOL_HOPS: usize = 6;

fn drain_sse_lines(sse_buf: &mut Vec<u8>, flush_eof: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_nl) = sse_buf[cursor..].iter().position(|&b| b == b'\n') {
        let line_end = cursor + rel_nl;
        let line = String::from_utf8_lossy(&sse_buf[cursor..line_end])
            .trim()
            .to_string();
        if !line.is_empty() {
            out.push(line);
        }
        cursor = line_end + 1;
    }
    if cursor > 0 {
        sse_buf.drain(..cursor);
    }
    if flush_eof && !sse_buf.is_empty() {
        let tail = String::from_utf8_lossy(sse_buf).trim().to_string();
        sse_buf.clear();
        if !tail.is_empty() {
            out.push(tail);
        }
    } else if sse_buf.len() > MAX_SSE_LINE_BUFFER_BYTES {
        sse_buf.clear();
    }
    out
}

fn append_budget_skipped_tool_results<I>(
    wire_messages: &mut Vec<Value>,
    remaining_calls: I,
    reason: &str,
) where
    I: IntoIterator<Item = PendingToolCall>,
{
    for call in remaining_calls {
        wire_messages.push(json!({
            "role": "tool",
            "tool_call_id": call.id,
            "name": call.name,
            "content": format!(
                "[colab: {reason}; '{}' skipped. Write your complete final answer in plain text/Markdown now using the context already gathered.]",
                call.name
            ),
        }));
    }
}

#[allow(dead_code)]
fn build_strict_openai_wire_body(
    wire_messages: &[Value],
    model_id: Option<&str>,
    max_tokens: i64,
    temperature: f64,
    tools: Option<Value>,
) -> Value {
    build_strict_openai_wire_body_ext(
        wire_messages,
        model_id,
        max_tokens,
        temperature,
        tools,
        true,
    )
}

fn build_strict_openai_wire_body_ext(
    wire_messages: &[Value],
    model_id: Option<&str>,
    max_tokens: i64,
    temperature: f64,
    tools: Option<Value>,
    include_usage: bool,
) -> Value {
    let mut body = json!({
        "model": model_id.unwrap_or("default"),
        "messages": wire_messages,
        "stream": true,
        "temperature": temperature,
    });
    if include_usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if max_tokens > 0 {
        body["max_tokens"] = json!(max_tokens);
    }
    if let Some(t) = tools {
        body["tools"] = t;
    }
    body
}

async fn probe_endpoint_model_id(http: &Client, base_url: &str) -> Option<String> {
    let url = format!("{base_url}/v1/models");
    let resp = http
        .get(&url)
        .timeout(Duration::from_millis(1200))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    val.pointer("/data/0/id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[derive(Default, Clone, Debug)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[allow(clippy::too_many_arguments)]
async fn stream_completion(
    http: &Client,
    base_url: &str,
    messages: &[ChatMessage],
    max_tokens: i64,
    temperature: f64,
    thinking_mode: ThinkingMode,
    web_enabled: bool,
    shared_state: &Arc<Mutex<SharedClipboardState>>,
    print_model_prefix: bool,
) -> Result<StreamOutcome> {
    let url = format!("{base_url}/v1/chat/completions");
    let mut wire_messages: Vec<Value> = messages
        .iter()
        .map(|m| json!({ "role": m.role, "content": m.content }))
        .collect();

    let (
        pad_runner,
        win_tools_enabled,
        local_ws_root,
        emoji_enabled,
        configured_tool_hops,
        win_timeout_secs,
        dev_mode_enabled,
        dev_root_enabled,
    ) = match shared_state.lock() {
        Ok(st) => {
            let pr = if st.pad_auto_enabled {
                st.pad_transport.clone()
            } else {
                None
            };
            (
                pr,
                st.win_exec_enabled,
                if st.workspace_root.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    st.workspace_root.clone()
                },
                st.emoji_enabled,
                st.configured_tool_hops,
                st.win_timeout_secs,
                st.dev_mode_enabled,
                st.dev_root_enabled,
            )
        }
        Err(_) => (
            None,
            false,
            PathBuf::from("."),
            false,
            0,
            crate::pad::DEFAULT_WIN_EXEC_TIMEOUT_SECS,
            false,
            false,
        ),
    };
    let pad_tools_enabled = pad_runner.is_some();

    if web_enabled || pad_tools_enabled || win_tools_enabled || !emoji_enabled {
        if let Some(last_user) = wire_messages
            .iter_mut()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        {
            if let Some(orig) = last_user.get("content").and_then(Value::as_str) {
                let mut notes = Vec::new();
                let pad_note_owned;
                if web_enabled {
                    notes.push("Browser tools active (gh_view, web_read, web_search): call ONLY when external repos/packages/URLs (crate:<name>, docs:<crate>[::Item], pypi:<pkg>, npm:<pkg>) need verification; cite [S#] + SPDX license.");
                }
                if pad_tools_enabled {
                    let win_arch = crate::pad::resolve_pad_windows_arch();
                    pad_note_owned = format!(
                        "Remote Colab Linux/CUDA scratchpad tools active (pad_write, pad_exec, pad_read in /content/scratch/work with prebuilt Rust/Cargo, Zig/zig-cc-win/zig-cxx-win C+C++ Windows FFI shims, GCC/CMake/NVCC, Node/npm, Python/uv, Git): batch shell inspection/build/test commands into single pad_exec calls, and pass windows_target=true on pad_exec when cross-compiling Rust/C/C++ to Windows {win_arch} .exe/.dll."
                    );
                    notes.push(pad_note_owned.as_str());
                }
                if win_tools_enabled {
                    if dev_root_enabled {
                        notes.push("Local Windows host tool active (win_exec in .colab/pad, or repo workspace root when root=true): set sync_from_pad=true to pull & run cross-compiled Windows .exe/.dll binaries natively on Windows, set sync_to_pad=true to push .colab/pad files up to Colab, or pass root=true to inspect/test the local repository root.");
                    } else {
                        notes.push("Local Windows host tool active (win_exec in .colab/pad): set sync_from_pad=true to pull & run cross-compiled Windows .exe binaries natively on Windows, and set sync_to_pad=true to push locally generated/edited files in .colab/pad back up to /content/scratch/work on Colab.");
                    }
                }
                if !emoji_enabled {
                    notes.push("Output plain text and Markdown without emojis.");
                }
                let hinted = format!("{orig}\n\n[{}]", notes.join(" "));
                last_user["content"] = Value::String(hinted);
            }
        }
    }

    let started = Instant::now();
    let mut metrics = TurnMetrics::default();
    let mut last_hop_gen_secs: f64 = 0.0;
    let mut printed_answer_prefix = false;
    let mut tools_supported_on_backend = web_enabled || pad_tools_enabled || win_tools_enabled;
    let mut strict_openai_mode = false;
    let mut strict_include_usage = true;
    let mut cached_model_id: Option<String> = None;
    let mut accumulated_tool_wire_bytes: usize = 0;
    let mut wire_budget_exhausted = false;
    let mut post_budget_synthesis_attempted = false;
    let max_tool_hops = if configured_tool_hops == 0 {
        UNLIMITED_TOOL_HOPS
    } else {
        configured_tool_hops
    };

    let close_reasoning_ui = |active: &mut bool, mode: ThinkingMode, newline_after_on: bool| {
        if *active {
            *active = false;
            match mode {
                ThinkingMode::On => {
                    if newline_after_on {
                        eprint!("\x1b[0m\n\n");
                    } else {
                        eprint!("\x1b[0m");
                    }
                    let _ = io::stderr().flush();
                }
                ThinkingMode::Hide => {
                    eprint!("\r\x1b[2K\x1b[0m");
                    let _ = io::stderr().flush();
                }
                ThinkingMode::Off => {}
            }
        }
    };

    for hop in 0..=(max_tool_hops + 1) {
        // Keep `tools` present across every hop so `llama-server --jinja` never invalidates its
        // token-0 KV prefix cache or disables its `<tool_call>` parser on the final synthesis pass.
        let mut emoji_think_filter = crate::pad::EmojiStreamFilter::new();
        let mut emoji_content_filter = crate::pad::EmojiStreamFilter::new();
        let allow_tools = tools_supported_on_backend;
        let active_tools = build_combined_tool_definitions_ext(
            allow_tools && web_enabled,
            allow_tools && pad_tools_enabled,
            allow_tools && win_tools_enabled,
            dev_root_enabled,
        );
        let body = if strict_openai_mode {
            build_strict_openai_wire_body_ext(
                &wire_messages,
                cached_model_id.as_deref(),
                max_tokens,
                temperature,
                active_tools.clone(),
                strict_include_usage,
            )
        } else {
            build_completion_wire_body_with_tools_ext(
                &wire_messages,
                max_tokens,
                temperature,
                thinking_mode,
                allow_tools && web_enabled,
                allow_tools && pad_tools_enabled,
                allow_tools && win_tools_enabled,
                dev_root_enabled,
            )
        };

        let mut resp = tokio::select! {
            res = http.post(&url).json(&body).send() => {
                res.context("Failed sending request to local inference tunnel")?
            }
            _ = tokio::signal::ctrl_c() => {
                metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                return Ok(StreamOutcome::Aborted(String::new(), metrics));
            }
        };

        if !resp.status().is_success() && !strict_openai_mode && hop == 0 {
            let status = resp.status();
            let err_text = resp.text().await.unwrap_or_default();
            if matches!(status.as_u16(), 400 | 422)
                && (err_text.contains("model")
                    || err_text.contains("n_predict")
                    || err_text.contains("cache_prompt")
                    || err_text.contains("timings_per_token")
                    || err_text.contains("chat_template_kwargs")
                    || err_text.contains("stream_options")
                    || err_text.contains("include_usage")
                    || err_text.contains("extra_forbidden")
                    || err_text.contains("Unrecognized request argument"))
            {
                strict_openai_mode = true;
                if err_text.contains("stream_options") || err_text.contains("include_usage") {
                    strict_include_usage = false;
                }
                cached_model_id = probe_endpoint_model_id(http, base_url).await;
                let strict_tools = build_combined_tool_definitions_ext(
                    allow_tools && web_enabled,
                    allow_tools && pad_tools_enabled,
                    allow_tools && win_tools_enabled,
                    dev_root_enabled,
                );
                let strict_body = build_strict_openai_wire_body_ext(
                    &wire_messages,
                    cached_model_id.as_deref(),
                    max_tokens,
                    temperature,
                    strict_tools,
                    strict_include_usage,
                );
                resp = tokio::select! {
                    res = http.post(&url).json(&strict_body).send() => {
                        res.context("Failed sending OpenAI-compatible request to endpoint")?
                    }
                    _ = tokio::signal::ctrl_c() => {
                        metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                        return Ok(StreamOutcome::Aborted(String::new(), metrics));
                    }
                };
            } else if allow_tools && matches!(status.as_u16(), 400 | 422 | 500 | 501) {
                eprintln!(
                    "\x1b[33m[colab] Backend rejected tool definitions (HTTP {status}; launch llama-server with `--jinja` for `/web` tool calls) — retrying without tools.\x1b[0m"
                );
                tools_supported_on_backend = false;
                let fallback_body = build_completion_wire_body(
                    &wire_messages,
                    max_tokens,
                    temperature,
                    thinking_mode,
                    false,
                );
                resp = tokio::select! {
                    res = http.post(&url).json(&fallback_body).send() => {
                        res.context("Failed sending fallback request to local inference tunnel")?
                    }
                    _ = tokio::signal::ctrl_c() => {
                        metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                        return Ok(StreamOutcome::Aborted(String::new(), metrics));
                    }
                };
            } else {
                bail!("Inference server HTTP {status}: {err_text}");
            }
        }

        if !resp.status().is_success() {
            let mut status = resp.status();
            let mut err_text = resp.text().await.unwrap_or_default();

            let recovered_resp = if strict_openai_mode
                && strict_include_usage
                && hop == 0
                && matches!(status.as_u16(), 400 | 422)
                && (err_text.contains("stream_options") || err_text.contains("include_usage"))
            {
                strict_include_usage = false;
                let retry_body = build_strict_openai_wire_body_ext(
                    &wire_messages,
                    cached_model_id.as_deref(),
                    max_tokens,
                    temperature,
                    active_tools,
                    false,
                );
                let retry_resp = tokio::select! {
                    res = http.post(&url).json(&retry_body).send() => {
                        res.context("Failed sending OpenAI-compatible request without stream_options")?
                    }
                    _ = tokio::signal::ctrl_c() => {
                        metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                        return Ok(StreamOutcome::Aborted(String::new(), metrics));
                    }
                };
                if retry_resp.status().is_success() {
                    Some(retry_resp)
                } else {
                    status = retry_resp.status();
                    err_text = retry_resp.text().await.unwrap_or_default();
                    None
                }
            } else {
                None
            };

            resp = match recovered_resp {
                Some(ok_resp) => ok_resp,
                None if allow_tools
                    && hop == 0
                    && matches!(status.as_u16(), 400 | 422 | 500 | 501) =>
                {
                    eprintln!(
                        "\x1b[33m[colab] Backend rejected tool definitions (HTTP {status}) — retrying without tools.\x1b[0m"
                    );
                    tools_supported_on_backend = false;
                    let fallback_body = if strict_openai_mode {
                        build_strict_openai_wire_body_ext(
                            &wire_messages,
                            cached_model_id.as_deref(),
                            max_tokens,
                            temperature,
                            None,
                            strict_include_usage,
                        )
                    } else {
                        build_completion_wire_body(
                            &wire_messages,
                            max_tokens,
                            temperature,
                            thinking_mode,
                            false,
                        )
                    };
                    let fallback_resp = tokio::select! {
                        res = http.post(&url).json(&fallback_body).send() => {
                            res.context("Failed sending fallback request to local inference tunnel")?
                        }
                        _ = tokio::signal::ctrl_c() => {
                            metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                            return Ok(StreamOutcome::Aborted(String::new(), metrics));
                        }
                    };
                    if !fallback_resp.status().is_success() {
                        let st2 = fallback_resp.status();
                        let err2 = fallback_resp.text().await.unwrap_or_default();
                        bail!("Inference server HTTP {st2}: {err2}");
                    }
                    fallback_resp
                }
                None => bail!("Inference server HTTP {status}: {err_text}"),
            };
        }

        let mut stream = resp.bytes_stream();
        let mut sse_buf: Vec<u8> = Vec::new();
        let mut hop_reply = String::new();
        let mut hop_first_token_at: Option<Instant> = None;
        let mut in_reasoning = false;
        let mut hidden_reasoning_chunks: u64 = 0;
        let mut hop_reasoning_chunks: u64 = 0;
        let mut hop_finish_reason: Option<String> = None;
        let mut pending_calls: std::collections::BTreeMap<usize, PendingToolCall> =
            std::collections::BTreeMap::new();
        metrics.emitted_chunks = 0;
        last_hop_gen_secs = 0.0;

        loop {
            let maybe_chunk = tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => {
                    close_reasoning_ui(&mut in_reasoning, thinking_mode, false);
                    let partial_hop_secs = hop_first_token_at
                        .map(|t| t.elapsed().as_secs_f64())
                        .unwrap_or(0.0);
                    metrics.finalize_elapsed(partial_hop_secs, started.elapsed().as_secs_f64());
                    return Ok(StreamOutcome::Aborted(hop_reply, metrics));
                }
                chunk = stream.next() => chunk,
            };

            let flush_eof = maybe_chunk.is_none();
            if let Some(chunk) = maybe_chunk {
                let bytes = match chunk {
                    Ok(b) => b,
                    Err(e) => {
                        close_reasoning_ui(&mut in_reasoning, thinking_mode, false);
                        return Ok(StreamOutcome::Disconnected(hop_reply, e.to_string()));
                    }
                };
                sse_buf.extend_from_slice(&bytes);
            }

            let mut saw_done = false;
            for line in drain_sse_lines(&mut sse_buf, flush_eof) {
                if let Some(data) = line.strip_prefix("data:") {
                    let payload = data.trim();
                    if payload == "[DONE]" {
                        saw_done = true;
                        break;
                    }
                    if let Ok(val) = parse_sse_chunk_filtered(
                        payload,
                        emoji_enabled,
                        &mut emoji_think_filter,
                        &mut emoji_content_filter,
                    ) {
                        metrics.ingest_sse_json(&val);
                        if let Some(fr) = val
                            .pointer("/choices/0/finish_reason")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            hop_finish_reason = Some(fr.to_string());
                        }
                        if let Some(rtok) = val
                            .pointer("/choices/0/delta/reasoning_content")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                val.pointer("/choices/0/delta/reasoning")
                                    .and_then(|v| v.as_str())
                            })
                            .or_else(|| {
                                val.pointer("/choices/0/message/reasoning_content")
                                    .and_then(|v| v.as_str())
                            })
                        {
                            if !rtok.is_empty() {
                                if hop_first_token_at.is_none() {
                                    hop_first_token_at = Some(Instant::now());
                                }
                                hop_reasoning_chunks += 1;
                                metrics.emitted_chunks += 1;
                                match thinking_mode {
                                    ThinkingMode::On => {
                                        if !in_reasoning {
                                            in_reasoning = true;
                                            eprint!("\x1b[2m[thinking] ");
                                        }
                                        eprint!("{rtok}");
                                        let _ = io::stderr().flush();
                                    }
                                    ThinkingMode::Hide => {
                                        in_reasoning = true;
                                        hidden_reasoning_chunks += 1;
                                        if hidden_reasoning_chunks == 1
                                            || hidden_reasoning_chunks.is_multiple_of(8)
                                        {
                                            eprint!(
                                                "\r\x1b[2m[thinking... {} tok]\x1b[0m",
                                                hidden_reasoning_chunks
                                            );
                                            let _ = io::stderr().flush();
                                        }
                                    }
                                    ThinkingMode::Off => {}
                                }
                            }
                        }

                        if let Some(tc_arr) = val
                            .pointer("/choices/0/delta/tool_calls")
                            .or_else(|| val.pointer("/choices/0/message/tool_calls"))
                            .and_then(Value::as_array)
                        {
                            for tc in tc_arr {
                                let idx =
                                    tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                                let entry = pending_calls.entry(idx).or_default();
                                if let Some(id) = tc
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    entry.id = id.to_string();
                                }
                                if let Some(name) = tc
                                    .pointer("/function/name")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    entry.name = name.to_string();
                                }
                                if let Some(args) =
                                    tc.pointer("/function/arguments").and_then(Value::as_str)
                                {
                                    entry.arguments.push_str(args);
                                }
                            }
                        }

                        if let Some(raw_tok) = val
                            .pointer("/choices/0/delta/content")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                val.pointer("/choices/0/message/content")
                                    .and_then(|v| v.as_str())
                            })
                        {
                            let tok = if hop_reply.is_empty() {
                                raw_tok.trim_start_matches(['\r', '\n'])
                            } else {
                                raw_tok
                            };
                            if !tok.is_empty() {
                                close_reasoning_ui(&mut in_reasoning, thinking_mode, true);
                                if print_model_prefix && !printed_answer_prefix {
                                    printed_answer_prefix = true;
                                    print!("model> ");
                                }
                                if hop_first_token_at.is_none() {
                                    hop_first_token_at = Some(Instant::now());
                                }
                                metrics.emitted_chunks += 1;
                                print!("{tok}");
                                io::stdout().flush()?;
                                hop_reply.push_str(tok);
                            }
                        }
                    }
                }
            }
            if saw_done || flush_eof {
                break;
            }
        }

        if let Some(t0) = hop_first_token_at {
            last_hop_gen_secs = t0.elapsed().as_secs_f64();
        }
        close_reasoning_ui(&mut in_reasoning, thinking_mode, true);

        if pending_calls.is_empty() || !tools_supported_on_backend {
            metrics.finalize_elapsed(last_hop_gen_secs, started.elapsed().as_secs_f64());
            if let Some(reason) = diagnose_empty_hop_completion(
                &hop_reply,
                hop_reasoning_chunks,
                hop_finish_reason.as_deref(),
                print_model_prefix,
            ) {
                if printed_answer_prefix {
                    println!();
                    let _ = io::stdout().flush();
                }
                return Ok(StreamOutcome::EmptyCompletion(reason, metrics));
            }
            if print_model_prefix && !printed_answer_prefix {
                print!("model> ");
                io::stdout().flush()?;
            }
            return Ok(StreamOutcome::Completed(hop_reply, metrics));
        }

        if hop > max_tool_hops || post_budget_synthesis_attempted {
            let fallback = if hop_reply.trim().is_empty() {
                if wire_budget_exhausted {
                    format!(
                        "[Reached {} KiB transient tool payload budget without final text synthesis. Narrow the tool output or attach specific files.]",
                        MAX_TRANSIENT_TOOL_WIRE_BYTES / 1024
                    )
                } else {
                    format!(
                        "[Reached {max_tool_hops}/{max_tool_hops} autonomous tool hops without final text synthesis. Narrow the query or adjust `/hops <N>`.]"
                    )
                }
            } else {
                hop_reply
            };
            if print_model_prefix && !printed_answer_prefix {
                print!("model> ");
            }
            if !fallback.is_empty() && !printed_answer_prefix {
                print!("{fallback}");
            }
            io::stdout().flush()?;
            metrics.finalize_elapsed(last_hop_gen_secs, started.elapsed().as_secs_f64());
            return Ok(StreamOutcome::Completed(fallback, metrics));
        }

        if !hop_reply.is_empty() {
            println!();
            let _ = io::stdout().flush();
            if let Ok(mut st) = shared_state.lock() {
                let _ = st.source_ledger.ingest_inline_markers(&hop_reply);
            }
        }

        metrics.commit_tool_hop(last_hop_gen_secs);

        let mut tc_wire = Vec::new();
        let mut resolved_calls = Vec::new();
        for (idx, mut call) in pending_calls {
            if call.id.is_empty() {
                call.id = format!("call_{hop}_{idx}");
            }
            tc_wire.push(json!({
                "id": call.id,
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": call.arguments,
                }
            }));
            resolved_calls.push(call);
        }

        wire_messages.push(json!({
            "role": "assistant",
            "content": if hop_reply.is_empty() { Value::Null } else { Value::String(hop_reply) },
            "tool_calls": tc_wire,
        }));

        if hop == max_tool_hops || wire_budget_exhausted {
            post_budget_synthesis_attempted = true;
            let reason = if wire_budget_exhausted {
                format!(
                    "Tool payload budget ({} KiB) exhausted for this turn",
                    MAX_TRANSIENT_TOOL_WIRE_BYTES / 1024
                )
            } else {
                format!(
                    "Tool budget ({max_tool_hops}/{max_tool_hops} hops) exhausted for this turn"
                )
            };
            eprintln!(
                "\x1b[2m[colab] ({reason} — requesting final synthesis without tool execution)\x1b[0m"
            );
            append_budget_skipped_tool_results(&mut wire_messages, resolved_calls, &reason);
            continue;
        }

        let is_last_fetch_hop = hop + 1 == max_tool_hops;
        let mut calls_iter = resolved_calls.into_iter();
        while let Some(call) = calls_iter.next() {
            let call_t0 = Instant::now();
            let is_win_call = call.name == "win_exec";
            let is_pad_call = matches!(call.name.as_str(), "pad_write" | "pad_exec" | "pad_read");
            let tx_kind = if is_win_call {
                "local-win"
            } else if is_pad_call {
                pad_runner
                    .as_ref()
                    .map(|r| r.kind_label())
                    .unwrap_or("offline")
            } else {
                "https"
            };
            let (mut tool_out, _summary) = if is_win_call {
                eprintln!(
                    "\x1b[2m[win] {}({})\x1b[0m",
                    call.name,
                    crate::pad::summarize_win_tool_args(&call.arguments)
                );
                if win_tools_enabled {
                    let res = tokio::select! {
                        r = crate::pad::execute_win_tool_with_options(pad_runner.as_ref(), &local_ws_root, &call.arguments, win_timeout_secs, dev_root_enabled) => r,
                        _ = tokio::signal::ctrl_c() => {
                            metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                            return Ok(StreamOutcome::Aborted(String::new(), metrics));
                        }
                    };
                    eprintln!("\x1b[2m[win]   -> {}\x1b[0m", res.1);
                    res
                } else {
                    let msg =
                        "Local Windows execution is disabled (enable with `/win on`).".to_string();
                    (msg.clone(), msg)
                }
            } else if is_pad_call {
                eprintln!(
                    "\x1b[2m[pad] {}({})\x1b[0m",
                    call.name,
                    crate::pad::summarize_pad_tool_args(&call.arguments)
                );
                if let Some(ref runner) = pad_runner {
                    let res = tokio::select! {
                        r = crate::pad::execute_pad_tool(runner, &call.name, &call.arguments) => r,
                        _ = tokio::signal::ctrl_c() => {
                            metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                            return Ok(StreamOutcome::Aborted(String::new(), metrics));
                        }
                    };
                    eprintln!("\x1b[2m[pad]   -> {}\x1b[0m", res.1);
                    res
                } else {
                    let msg = "Remote scratchpad is not attached to this session.".to_string();
                    (msg.clone(), msg)
                }
            } else if matches!(call.name.as_str(), "gh_view" | "web_read" | "web_search") {
                eprintln!(
                    "\x1b[2m[web] {}({})\x1b[0m",
                    call.name,
                    crate::browse::summarize_tool_args(&call.arguments)
                );
                if web_enabled {
                    let mut ledger_snap = shared_state
                        .lock()
                        .map(|st| st.source_ledger.clone())
                        .unwrap_or_default();

                    let res = tokio::select! {
                        r = crate::browse::execute_web_tool(http, &call.name, &call.arguments, &mut ledger_snap) => r,
                        _ = tokio::signal::ctrl_c() => {
                            metrics.finalize_elapsed(0.0, started.elapsed().as_secs_f64());
                            return Ok(StreamOutcome::Aborted(String::new(), metrics));
                        }
                    };

                    eprintln!("\x1b[2m[web]   -> {}\x1b[0m", res.1);
                    if let Ok(mut st) = shared_state.lock() {
                        st.source_ledger = ledger_snap;
                    }
                    res
                } else {
                    let msg = "Autonomous web/GitHub tools are disabled (enable with `/web on`)."
                        .to_string();
                    (msg.clone(), msg)
                }
            } else {
                let msg = format!("Unknown or disabled tool '{}'.", call.name);
                (msg.clone(), msg)
            };

            accumulated_tool_wire_bytes =
                accumulated_tool_wire_bytes.saturating_add(tool_out.len());
            let budget_exhausted = accumulated_tool_wire_bytes >= MAX_TRANSIENT_TOOL_WIRE_BYTES;
            if budget_exhausted {
                wire_budget_exhausted = true;
            }

            if dev_mode_enabled {
                eprintln!(
                    "\x1b[2m[dev] hop #{} tool={} transport={} elapsed={}ms payload={}B\x1b[0m",
                    hop + 1,
                    call.name,
                    tx_kind,
                    call_t0.elapsed().as_millis(),
                    tool_out.len()
                );
            }

            if is_last_fetch_hop || budget_exhausted {
                tool_out.push_str(
                    "\n\n[colab: Tool budget reached for this turn. Synthesize your final answer now without calling additional tools.]",
                );
            }

            wire_messages.push(json!({
                "role": "tool",
                "tool_call_id": call.id,
                "name": call.name,
                "content": tool_out,
            }));
            if budget_exhausted {
                let reason = format!(
                    "Tool payload budget ({} KiB) reached for this turn",
                    MAX_TRANSIENT_TOOL_WIRE_BYTES / 1024
                );
                append_budget_skipped_tool_results(&mut wire_messages, calls_iter, &reason);
                break;
            }
        }
    }

    metrics.finalize_elapsed(last_hop_gen_secs, started.elapsed().as_secs_f64());
    Ok(StreamOutcome::EmptyCompletion(
        "Tool hop loop terminated without final answer.".to_string(),
        metrics,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustyline::history::DefaultHistory;
    use tempfile::tempdir;

    #[test]
    fn expand_at_mentions_resolves_single_and_quoted_files_while_ignoring_decorators() {
        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let docs_dir = dir.path().join("my docs");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&docs_dir).unwrap();

        fs::write(
            src_dir.join("lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .unwrap();
        fs::write(
            docs_dir.join("spec.md"),
            "# Architecture Spec\nClean prefix.",
        )
        .unwrap();

        let prompt = "Check @router.post decorator, compare @src/lib.rs with @\"my docs/spec.md\", and ignore user@example.com.";
        let (expanded, count, bytes) = expand_at_mentions(prompt, dir.path(), 32 * 1024);

        assert_eq!(count, 2);
        assert!(bytes > 0);
        assert!(expanded.contains("--- BEGIN FILE: src/lib.rs ---"));
        assert!(expanded.contains("pub fn add(a: i32, b: i32)"));
        assert!(expanded.contains("--- BEGIN FILE: my docs/spec.md ---"));
        assert!(expanded.contains("# Architecture Spec"));
        assert!(!expanded.contains("router.post"));
        assert!(!expanded.contains("example.com"));
    }

    #[test]
    fn expand_at_mentions_filters_ignored_dirs_lockfiles_and_binaries() {
        let dir = tempdir().unwrap();
        let ws = dir.path();

        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join("target").join("debug")).unwrap();
        fs::create_dir_all(ws.join(".git")).unwrap();
        fs::create_dir_all(ws.join("node_modules").join("pkg")).unwrap();

        fs::write(ws.join("src").join("clean.rs"), "fn main() {}\n").unwrap();
        fs::write(ws.join("src").join("blob.bin"), b"ELF\x00\x01\x02binary").unwrap();
        fs::write(ws.join("Cargo.lock"), "[[package]]\nname = \"ignored\"\n").unwrap();
        fs::write(
            ws.join("target").join("debug").join("build.rs"),
            "// ignored target",
        )
        .unwrap();
        fs::write(ws.join(".git").join("config"), "[core]").unwrap();
        fs::write(
            ws.join("node_modules").join("pkg").join("index.js"),
            "module.exports = {}",
        )
        .unwrap();

        let (expanded, count, _bytes) = expand_at_mentions("Audit @.", ws, 32 * 1024);

        assert_eq!(
            count, 1,
            "only src/clean.rs should pass directory/file/binary filters"
        );
        assert!(expanded.contains("src/clean.rs"));
        assert!(!expanded.contains("blob.bin"));
        assert!(!expanded.contains("Cargo.lock"));
        assert!(!expanded.contains("ignored target"));
        assert!(!expanded.contains("[core]"));
        assert!(!expanded.contains("module.exports"));
    }

    #[test]
    fn expand_at_mentions_enforces_strict_byte_budget_cap() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("pkg");
        fs::create_dir_all(&sub).unwrap();

        // Alphabetical order: a_small.txt (20B) fits in 64B budget; b_huge.txt (200B) exceeds remaining budget
        fs::write(sub.join("a_small.txt"), "12345678901234567890").unwrap();
        fs::write(sub.join("b_huge.txt"), "X".repeat(200)).unwrap();

        let (expanded, count, bytes) = expand_at_mentions("Inspect @pkg", dir.path(), 64);

        assert_eq!(count, 1);
        assert_eq!(bytes, 20);
        assert!(expanded.contains("pkg/a_small.txt"));
        assert!(!expanded.contains("pkg/b_huge.txt"));
    }

    #[test]
    fn pinned_prefix_loads_deterministically_and_preserves_index_zero_with_system_prompt() {
        let dir = tempdir().unwrap();
        let ctx_dir = dir.path().join(".colab").join("context");
        fs::create_dir_all(&ctx_dir).unwrap();

        fs::write(ctx_dir.join("02_rules.md"), "Rule B").unwrap();
        fs::write(ctx_dir.join("01_arch.md"), "Arch A").unwrap();

        let resolved = resolve_preset_dir(None, dir.path());
        assert_eq!(resolved.as_deref(), Some(ctx_dir.as_path()));

        let (block, files, bytes) = load_pinned_prefix_context(&ctx_dir, 16 * 1024).unwrap();
        assert_eq!(files, 2);
        assert_eq!(bytes, 12);

        let pos_a = block.find("01_arch.md").unwrap();
        let pos_b = block.find("02_rules.md").unwrap();
        assert!(
            pos_a < pos_b,
            "pinned files must stay sorted for deterministic token-0 KV caching"
        );

        let combined = compose_system_message(&block, Some("Reply concisely in Rust.")).unwrap();
        assert!(
            combined.starts_with("Pinned workspace reference files"),
            "pinned KV prefix must remain at byte 0 even when /system is updated"
        );
        assert!(combined.ends_with("Reply concisely in Rust."));
    }

    #[test]
    fn public_clone_fallback_skips_missing_preset_and_bootstrap_cleanly() {
        let isolated = tempdir().unwrap();
        let sub = isolated.path().join("project");
        fs::create_dir_all(&sub).unwrap();

        let prev_env = std::env::var_os("COLAB_PRESET_DIR");
        std::env::remove_var("COLAB_PRESET_DIR");
        assert!(resolve_preset_dir(None, &sub).is_none());
        if let Some(v) = prev_env {
            std::env::set_var("COLAB_PRESET_DIR", v);
        }
        let (block, count, bytes) =
            load_pinned_prefix_context(&sub.join("nonexistent"), 16 * 1024).unwrap();
        assert!(block.is_empty());
        assert_eq!(count, 0);
        assert_eq!(bytes, 0);

        // Explicit session name bypasses bootstrap immediately
        assert_eq!(
            pick_or_bootstrap_session(&[], Some("my-gpu"), &sub).unwrap(),
            Some("my-gpu".to_string())
        );
    }

    #[test]
    fn extract_last_fenced_code_block_and_aborted_transcript_formatting() {
        let reply = "First block:\n```toml\n[package]\nname = \"demo\"\n```\nUpdated:\n```rust\nfn ok() -> bool {\n    true\n}\n```\nDone.";
        let extracted = extract_last_fenced_code_block(reply).unwrap();
        assert_eq!(extracted, "fn ok() -> bool {\n    true\n}");
        assert!(extract_last_fenced_code_block("Plain prose without fences").is_none());

        let mut clip = SharedClipboardState::default();
        clip.transcript.push(TranscriptTurn {
            role: "user".to_string(),
            content: "Write parser".to_string(),
            removed_from_context: true,
        });
        clip.transcript.push(TranscriptTurn {
            role: "assistant".to_string(),
            content: "Partial output...".to_string(),
            removed_from_context: true,
        });
        clip.transcript.push(TranscriptTurn {
            role: "user".to_string(),
            content: "Write compact parser".to_string(),
            removed_from_context: false,
        });

        let formatted = clip.format_full_transcript();
        assert!(formatted.contains("## User [removed from model context]\nWrite parser"));
        assert!(formatted.contains("## Assistant [removed from model context]\nPartial output..."));
        assert!(formatted.contains("## User\nWrite compact parser"));
    }

    #[test]
    fn tab_completer_suggests_at_mentions_and_slash_commands() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("src").join("chat.rs"), "// chat").unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();
        fs::write(dir.path().join("Cargo.lock"), "# ignored lock").unwrap();

        let helper = ChatHelper {
            workspace_root: dir.path().to_path_buf(),
        };
        let hist = DefaultHistory::new();
        let ctx = rustyline::Context::new(&hist);

        let (start, slash_hits) = helper.complete("/pi", 3, &ctx).unwrap();
        assert_eq!(start, 0);
        assert!(slash_hits.iter().any(|p| p.replacement == "/pinned"));

        let line = "Explain @";
        let (at_pos, root_hits) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(at_pos, 8);
        assert!(root_hits.iter().any(|p| p.replacement == "@src/"));
        assert!(root_hits.iter().any(|p| p.replacement == "@Cargo.toml"));
        assert!(root_hits.iter().any(|p| p.replacement == "@gh:"));
        assert!(root_hits.iter().any(|p| p.replacement == "@crate:"));
        assert!(root_hits.iter().any(|p| p.replacement == "@docs:"));
        assert!(root_hits.iter().any(|p| p.replacement == "@npm:"));
        assert!(root_hits.iter().any(|p| p.replacement == "@pypi:"));
        assert!(root_hits
            .iter()
            .any(|p| p.replacement == concat!("@https", "://")));

        let np_line = "Inspect @np";
        let (np_pos, np_hits) = helper.complete(np_line, np_line.len(), &ctx).unwrap();
        assert_eq!(np_pos, 8);
        assert_eq!(np_hits.len(), 1);
        assert_eq!(np_hits[0].replacement, "@npm:");
        assert!(!root_hits.iter().any(|p| p.replacement.contains("target")));
        assert!(!root_hits
            .iter()
            .any(|p| p.replacement.contains("Cargo.lock")));

        let cr_line = "Inspect @cr";
        let (cr_pos, cr_hits) = helper.complete(cr_line, cr_line.len(), &ctx).unwrap();
        assert_eq!(cr_pos, 8);
        assert_eq!(cr_hits.len(), 1);
        assert_eq!(cr_hits[0].replacement, "@crate:");

        let colon_line = "Inspect @gh:dedsec";
        let (_, colon_hits) = helper.complete(colon_line, colon_line.len(), &ctx).unwrap();
        assert!(colon_hits.is_empty());
    }

    #[test]
    fn metrics_parses_llama_timings_props_and_formats_context_footer() {
        let props = json!({
            "total_slots": 1,
            "default_generation_settings": {
                "n_ctx": 24576
            }
        });
        assert_eq!(parse_max_ctx_from_props_or_slots(&props), Some(24576));

        let multi_slot_props = json!({
            "total_slots": 2,
            "n_ctx": 49152
        });
        assert_eq!(
            parse_max_ctx_from_props_or_slots(&multi_slot_props),
            Some(24576)
        );

        let sse_chunk = json!({
            "choices": [{ "delta": {}, "finish_reason": "stop" }],
            "timings": {
                "cache_n": 4200,
                "prompt_n": 612,
                "prompt_per_second": 1480.4,
                "predicted_n": 318,
                "predicted_per_second": 42.63
            }
        });

        let mut metrics = TurnMetrics::default();
        metrics.ingest_sse_json(&sse_chunk);
        assert_eq!(metrics.current_context_tokens(0), 4200 + 612 + 318);

        let footer = metrics.format_footer(Some(24576), 0);
        assert!(footer.contains("ctx: 5,130 / 24,576 (20.9%)"));
        assert!(footer.contains("cache: 4,200 hit + 612 new @ 1480 tok/s"));
        assert!(footer.contains("gen: 318 tok @ 42.6 tok/s"));
        assert!(footer.starts_with("\x1b[2m"), "under 75% should render dim");

        // Near-limit (>= 90%) switches ANSI color to red warning
        let near_full = metrics.format_footer(Some(5400), 0);
        assert!(near_full.starts_with("\x1b[31m"));
    }

    #[test]
    fn auto_trim_evicts_oldest_pairs_above_95_pct_while_preserving_pinned_system_and_latest_turn() {
        let mut stats = ContextStats::default();
        let mut history = vec![
            ChatMessage {
                role: "system".to_string(),
                content: "PINNED_KV_PREFIX_RULES ".repeat(20),
            },
            ChatMessage {
                role: "user".to_string(),
                content: "Old turn 1 question ".repeat(40),
            },
            ChatMessage {
                role: "assistant".to_string(),
                content: "Old turn 1 answer ".repeat(40),
            },
            ChatMessage {
                role: "user".to_string(),
                content: "Old turn 2 question ".repeat(40),
            },
            ChatMessage {
                role: "assistant".to_string(),
                content: "Old turn 2 answer ".repeat(40),
            },
            ChatMessage {
                role: "user".to_string(),
                content: "Newest coding prompt that must stay".to_string(),
            },
        ];

        let mut transcript: Vec<TranscriptTurn> = history
            .iter()
            .map(|m| TranscriptTurn {
                role: m.role.clone(),
                content: m.content.clone(),
                removed_from_context: false,
            })
            .collect();

        // Set tight 1,000-token max_ctx so 95% ceiling (950) minus headroom forces eviction of oldest turns
        let (evicted, est_after, ceiling) =
            auto_trim_history_for_budget(&mut history, 1000, 128, &mut stats);

        assert_eq!(ceiling, 950);
        assert!(
            !evicted.is_empty(),
            "oldest turns should be evicted above 95% budget"
        );
        assert!(est_after <= 950);
        assert_eq!(
            history[0].role, "system",
            "index-0 pinned KV system prompt must never be evicted"
        );
        assert!(history[0].content.starts_with("PINNED_KV_PREFIX_RULES"));
        assert_eq!(
            history.last().unwrap().content,
            "Newest coding prompt that must stay",
            "latest user prompt must never be evicted"
        );

        mark_trimmed_in_transcript(&mut transcript, &evicted);
        assert!(
            !transcript[0].removed_from_context,
            "system prompt stays active in transcript"
        );
        assert!(
            transcript[1].removed_from_context,
            "evicted turn 1 user marked removed in transcript"
        );
        assert!(
            transcript[2].removed_from_context,
            "evicted turn 1 reply marked removed in transcript"
        );

        let report = render_ctx_report(
            &history,
            Some(1000),
            Some(Path::new(".colab/context")),
            2,
            460,
            Some("Concise Rust"),
            &stats,
        );
        assert!(report.contains("Context Window Breakdown:"));
        assert!(report.contains("Auto-trim:   95.0% ceiling (950 tok)"));
        assert!(report.contains("Pinned KV:"));
        assert!(report.contains("Chat turns:"));
    }

    #[test]
    fn transcript_round_trips_active_and_removed_turns_including_nested_markdown_headings() {
        let turns = vec![
            TranscriptTurn {
                role: "system".to_string(),
                content: "PINNED_KV_THAT_SHOULD_NOT_DUPLICATE\n\nCustom Rust system rule".to_string(),
                removed_from_context: false,
            },
            TranscriptTurn {
                role: "user".to_string(),
                content: "Explain @src/ssh.rs".to_string(),
                removed_from_context: false,
            },
            TranscriptTurn {
                role: "assistant".to_string(),
                content: "## Architecture Notes\nHere is a nested heading and fence:\n```rust\nfn demo() {}\n```".to_string(),
                removed_from_context: false,
            },
            TranscriptTurn {
                role: "user".to_string(),
                content: "Aborted essay prompt".to_string(),
                removed_from_context: true,
            },
            TranscriptTurn {
                role: "assistant".to_string(),
                content: "Partial output before Ctrl+C...".to_string(),
                removed_from_context: true,
            },
        ];

        let serialized = serialize_resumable_transcript(&turns, Some("Custom Rust system rule"));
        assert!(!serialized.contains("PINNED_KV_THAT_SHOULD_NOT_DUPLICATE"));

        let parsed = parse_resumable_transcript(&serialized).unwrap();
        assert_eq!(
            parsed.user_system_override.as_deref(),
            Some("Custom Rust system rule")
        );
        assert_eq!(
            parsed.active_messages.len(),
            2,
            "only active user/assistant turns should re-enter model context"
        );
        assert!(parsed.active_messages[1]
            .content
            .contains("## Architecture Notes"));
        assert_eq!(
            parsed.transcript_turns.len(),
            4,
            "both active and removed turns must be preserved in visual transcript"
        );
        assert!(parsed.transcript_turns[2].removed_from_context);
        assert!(parsed.transcript_turns[3].removed_from_context);
    }

    #[test]
    fn normalize_endpoint_handles_ports_hosts_and_strips_v1_suffixes() {
        assert_eq!(
            normalize_endpoint_base_url("8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_endpoint_base_url("127.0.0.1:9931/").unwrap(),
            "http://127.0.0.1:9931"
        );
        assert_eq!(
            normalize_endpoint_base_url("http://localhost:11434/v1").unwrap(),
            "http://localhost:11434"
        );
        assert_eq!(
            normalize_endpoint_base_url("https://llm.example.com/v1/chat/completions").unwrap(),
            "https://llm.example.com"
        );
        assert!(normalize_endpoint_base_url("   ").is_err());
    }

    #[test]
    fn resumed_scrollback_replays_turns_and_collapses_expanded_file_attachments() {
        let turns = vec![
            TranscriptTurn {
                role: "user".to_string(),
                content: "--- BEGIN FILE: src/ssh.rs ---\nfn huge_dump() {}\n--- END FILE ---\n\nAudit @src/ssh.rs".to_string(),
                removed_from_context: false,
            },
            TranscriptTurn {
                role: "assistant".to_string(),
                content: "Looks clean and isolated.".to_string(),
                removed_from_context: false,
            },
            TranscriptTurn {
                role: "user".to_string(),
                content: "Draft aborted query".to_string(),
                removed_from_context: true,
            },
        ];

        let rendered = render_resumed_scrollback(&turns, Some(20));
        assert!(rendered.contains("you> Audit @src/ssh.rs"));
        assert!(rendered.contains("(1 attached file(s) restored in model context)"));
        assert!(
            !rendered.contains("fn huge_dump()"),
            "raw file dump must not flood terminal scrollback"
        );
        assert!(rendered.contains("model> Looks clean and isolated."));
        assert!(rendered.contains("Draft aborted query [removed from model context]"));
    }

    #[test]
    fn thinking_mode_preserves_llama_cache_fields_and_injects_disable_kwargs_when_off() {
        assert_eq!(ThinkingMode::parse("on"), Some(ThinkingMode::On));
        assert_eq!(ThinkingMode::parse("HIDE"), Some(ThinkingMode::Hide));
        assert_eq!(ThinkingMode::parse("off"), Some(ThinkingMode::Off));
        assert_eq!(ThinkingMode::parse("bogus"), None);

        let msgs = vec![ChatMessage {
            role: "user".to_string(),
            content: "hi".to_string(),
        }];

        let body_on = build_completion_request_body(&msgs, -1, 0.2, ThinkingMode::On);
        assert_eq!(body_on["cache_prompt"], json!(true));
        assert_eq!(body_on["timings_per_token"], json!(true));
        assert_eq!(body_on["n_predict"], json!(-1));
        assert!(body_on.get("chat_template_kwargs").is_none());
        assert!(body_on.get("reasoning_budget").is_none());

        let body_off = build_completion_request_body(&msgs, 512, 0.2, ThinkingMode::Off);
        assert_eq!(body_off["cache_prompt"], json!(true));
        assert_eq!(body_off["n_predict"], json!(512));
        assert_eq!(
            body_off.pointer("/chat_template_kwargs/enable_thinking"),
            Some(&json!(false))
        );
        assert_eq!(body_off.get("reasoning_budget"), Some(&json!(0)));

        let real_expanded = "--- BEGIN FILE: src/chat.rs ---\nfn body() {}\n--- END FILE: src/chat.rs ---\n\nCheck @src/chat.rs";
        let (count, clean) = split_attachments_from_user_prompt(real_expanded);
        assert_eq!(count, 1);
        assert_eq!(clean, "Check @src/chat.rs");
    }

    #[test]
    fn remote_mentions_source_collapse_and_kv_safe_eviction_breadcrumbs_round_trip() {
        let doc_url = concat!("https", "://", "docs.rs/tokio/latest/tokio/");
        let prompt = format!(
            "Compare @src/main.rs with @gh:ggml-org/llama.cpp/README.md#L1-L20 and @{doc_url}."
        );
        let rem = extract_remote_mention_targets(&prompt);
        assert_eq!(rem.len(), 2);
        assert!(rem.contains(&"gh:ggml-org/llama.cpp/README.md#L1-L20".to_string()));
        assert!(rem.contains(&doc_url.to_string()));

        // Local expand_at_mentions skips remote @gh: and @http(s) targets cleanly
        let dir = tempdir().unwrap();
        let (_local, count, _bytes) = expand_at_mentions(&prompt, dir.path(), 16 * 1024);
        assert_eq!(count, 0);

        // Scrollback splitter collapses `--- BEGIN SOURCE [...] ---` blocks
        let gh_url = concat!(
            "https",
            "://",
            "[github.com/demo/gpl/blob/main/lib.rs](https://github.com/demo/gpl/blob/main/lib.rs)"
        );
        let expanded_turn = format!(
            "--- BEGIN SOURCE [S1 | {gh_url} | license: GPL-3.0] ---\nfn gpl_fn() {{}}\n--- END SOURCE [S1] ---\n\nInspect @gh:demo/gpl/lib.rs"
        );
        let (src_count, clean_p) = split_attachments_from_user_prompt(&expanded_turn);
        assert_eq!(src_count, 1);
        assert_eq!(clean_p, "Inspect @gh:demo/gpl/lib.rs");

        // KV-safe eviction breadcrumbs leave index-0 system prompt untouched and attach to surviving turn
        let mut ledger = crate::browse::SourceLedger::default();
        ledger.record(
            "gh:demo/gpl/lib.rs",
            gh_url,
            "demo/gpl/lib.rs",
            Some("GPL-3.0".into()),
            true,
            crate::browse::SCORE_CRITICAL,
            Some("Copyleft reference implementation".into()),
        );
        let mut history = vec![
            ChatMessage {
                role: "system".to_string(),
                content: "PINNED_INDEX_ZERO".to_string(),
            },
            ChatMessage {
                role: "user".to_string(),
                content: "Follow-up after Turn 1 was evicted".to_string(),
            },
        ];
        refresh_eviction_breadcrumbs(&mut history, &ledger);
        assert_eq!(history[0].content, "PINNED_INDEX_ZERO");
        assert!(history[1]
            .content
            .contains("[S1 | score 3/3 | license: GPL-3.0]"));
        assert!(history[1]
            .content
            .contains("Copyleft reference implementation"));

        // Transcript serialization round-trips SourceLedger entries
        let md = serialize_resumable_transcript_with_sources(&[], None, ledger.entries());
        let parsed = parse_resumable_transcript(&md).unwrap();
        assert_eq!(parsed.sources.len(), 1);
        assert_eq!(parsed.sources[0].license.as_deref(), Some("GPL-3.0"));
    }

    #[test]
    fn web_mode_wire_body_includes_tools_only_when_enabled() {
        assert_eq!(parse_web_mode_flag("on"), Some(true));
        assert_eq!(parse_web_mode_flag("OFF"), Some(false));
        assert_eq!(parse_web_mode_flag("invalid"), None);

        let wire = vec![json!({ "role": "user", "content": "check docs" })];
        let body_no_web = build_completion_wire_body(&wire, -1, 0.2, ThinkingMode::On, false);
        assert!(body_no_web.get("tools").is_none());

        let body_with_web = build_completion_wire_body(&wire, -1, 0.2, ThinkingMode::On, true);
        assert_eq!(body_with_web["tools"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn calibration_ignores_thinking_and_tool_hops_preventing_false_trim() {
        let mut stats = ContextStats::default();
        let big_code = "pub fn sample_line(x: usize) -> usize { x + 1 }\n".repeat(1300); // ~62.4 KB

        // 1. Multi-hop tool turn with huge transient server tokens must NOT skew tokens_per_byte
        let small_hist = vec![
            ChatMessage {
                role: "user".into(),
                content: "Use gh_view".into(),
            },
            ChatMessage {
                role: "assistant".into(),
                content: "Short summary.".into(),
            },
        ];
        let tool_metrics = TurnMetrics {
            cache_tokens: Some(800),
            prompt_eval_tokens: Some(9500),
            gen_tokens: Some(1200),
            tool_hops_used: 2,
            ..Default::default()
        };
        let baseline_ratio = stats.tokens_per_byte;
        stats.observe_turn(&small_hist, 14, &tool_metrics, true);
        assert_eq!(
            stats.tokens_per_byte, baseline_ratio,
            "tool hops must not corrupt tokens_per_byte"
        );
        assert!(stats.last_exact_context_tokens.is_none());

        // 2. Non-tool turn with 62 KB @file + 3,115 gen tokens (mostly <think>) calibrates strictly on prompt tokens
        let mut heavy_hist = vec![
            ChatMessage {
                role: "user".into(),
                content: "Turn 1 question".into(),
            },
            ChatMessage {
                role: "assistant".into(),
                content: "Turn 1 reply".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: big_code,
            },
            ChatMessage {
                role: "assistant".into(),
                content: "Concise audit.".into(),
            },
        ];
        let think_metrics = TurnMetrics {
            cache_tokens: Some(17_612),
            prompt_eval_tokens: Some(1_005),
            gen_tokens: Some(3_115),
            tool_hops_used: 0,
            ..Default::default()
        };
        stats.observe_turn(&heavy_hist, 14, &think_metrics, true);
        assert!(
            stats.tokens_per_byte > 0.24 && stats.tokens_per_byte < 0.34,
            "expected ~0.29 tok/byte, got {}",
            stats.tokens_per_byte
        );

        // Next turn on a 32,768-token window must NOT falsely auto-trim Turn 1
        heavy_hist.push(ChatMessage {
            role: "user".into(),
            content: "Follow-up question".into(),
        });
        let (evicted, est_tok, _) =
            auto_trim_history_for_budget(&mut heavy_hist, 32_768, -1, &mut stats);
        assert!(
            evicted.is_empty(),
            "19k tokens on a 32k window must not auto-trim (est={est_tok})"
        );
    }

    #[test]
    fn package_mentions_extract_cleanly_and_skip_local_filesystem() {
        let prompt = "Compare @crate:tokio@1.40.0, @docs:anyhow::Error, @pypi:fastapi==0.115.0, @npm:zod@3.23.8, and @npm:@types/node@22.7.5.";
        let targets = extract_remote_mention_targets(prompt);
        assert_eq!(targets.len(), 5);
        assert!(targets.contains(&"crate:tokio@1.40.0".to_string()));
        assert!(targets.contains(&"docs:anyhow::Error".to_string()));
        assert!(targets.contains(&"pypi:fastapi==0.115.0".to_string()));
        assert!(targets.contains(&"npm:zod@3.23.8".to_string()));
        assert!(targets.contains(&"npm:@types/node@22.7.5".to_string()));

        let dir = tempdir().unwrap();
        let (_local, count, _bytes) = expand_at_mentions(prompt, dir.path(), 16 * 1024);
        assert_eq!(count, 0);
    }

    #[test]
    fn combined_web_and_pad_wire_tools_and_tab_completion_work() {
        let msgs = vec![json!({ "role": "user", "content": "Build & test" })];
        let web_only =
            build_completion_wire_body_with_pad(&msgs, -1, 0.2, ThinkingMode::On, true, false);
        assert_eq!(web_only["tools"].as_array().unwrap().len(), 3);

        let pad_only =
            build_completion_wire_body_with_pad(&msgs, -1, 0.2, ThinkingMode::On, false, true);
        assert_eq!(pad_only["tools"].as_array().unwrap().len(), 3);

        let both =
            build_completion_wire_body_with_pad(&msgs, -1, 0.2, ThinkingMode::On, true, true);
        assert_eq!(both["tools"].as_array().unwrap().len(), 6);
        let all_seven = build_completion_wire_body_with_tools(
            &msgs,
            -1,
            0.2,
            ThinkingMode::On,
            true,
            true,
            true,
        );
        assert_eq!(all_seven["tools"].as_array().unwrap().len(), 7);

        let dir = tempdir().unwrap();
        let helper = ChatHelper {
            workspace_root: dir.path().to_path_buf(),
        };
        let hist = DefaultHistory::new();
        let ctx = rustyline::Context::new(&hist);
        let (_, hits) = helper.complete("/pa", 3, &ctx).unwrap();
        assert!(hits.iter().any(|p| p.replacement == "/pad"));
        assert!(hits.iter().any(|p| p.replacement == "/pad run "));
        assert!(hits.iter().any(|p| p.replacement == "/pad use "));
        let (_, ehits) = helper.complete("/em", 3, &ctx).unwrap();
        assert!(ehits.iter().any(|p| p.replacement == "/emoji"));
        let (_, whits) = helper.complete("/wi", 3, &ctx).unwrap();
        assert!(whits.iter().any(|p| p.replacement == "/win"));
        let (_, hhits) = helper.complete("/ho", 3, &ctx).unwrap();
        assert!(hhits.iter().any(|p| p.replacement == "/hops"));
        let (_, dhits) = helper.complete("/de", 3, &ctx).unwrap();
        assert!(dhits.iter().any(|p| p.replacement == "/dev"));
        assert!(dhits.iter().any(|p| p.replacement == "/dev root on"));
        let (_, uhits) = helper.complete("/up", 3, &ctx).unwrap();
        assert!(uhits.iter().any(|p| p.replacement == "/update"));
        assert!(uhits.iter().any(|p| p.replacement == "/update auto on"));
        let dev_root_body = build_completion_wire_body_with_tools_ext(
            &msgs,
            -1,
            0.2,
            ThinkingMode::On,
            false,
            false,
            true,
            true,
        );
        assert!(
            dev_root_body["tools"][0]["function"]["parameters"]["properties"]["root"].is_object()
        );
        assert_eq!(
            parse_hops_slash_args("unlimited --save").unwrap(),
            (Some(0), true)
        );
        assert_eq!(parse_hops_slash_args("25").unwrap(), (Some(25), false));

        // SSE multibyte UTF-8 split across TCP chunks + EOF trailing line without '\n'
        let full_frame =
            "data: {\"choices\":[{\"delta\":{\"content\":\"æøå — ┌─┐ 🚀\"}}]}\ndata: [DONE]";
        let raw_bytes = full_frame.as_bytes();
        let em_pos = full_frame.find('—').unwrap();
        let mut sse_buf = Vec::new();
        sse_buf.extend_from_slice(&raw_bytes[..em_pos + 1]);
        assert!(drain_sse_lines(&mut sse_buf, false).is_empty());
        sse_buf.extend_from_slice(&raw_bytes[em_pos + 1..]);
        let lines_mid = drain_sse_lines(&mut sse_buf, false);
        assert_eq!(lines_mid.len(), 1);
        assert!(lines_mid[0].contains("æøå — ┌─┐ 🚀"));
        let lines_eof = drain_sse_lines(&mut sse_buf, true);
        assert_eq!(lines_eof, vec!["data: [DONE]"]);

        // Transcript round-trip with embedded '-->' in source metadata and '<!-- colab-turn:' inside attachments/fences
        let mut tricky_ledger = crate::browse::SourceLedger::default();
        tricky_ledger.record(
            "gh:demo/repo",
            "https://github.com/demo/repo",
            "demo --> arrow",
            Some("MIT".into()),
            true,
            crate::browse::SCORE_CRITICAL,
            Some("watch out for --> comment close".into()),
        );
        let tricky_turns = vec![
            TranscriptTurn {
                role: "user".into(),
                content: "--- BEGIN FILE: src/chat.rs ---\n<!-- colab-turn: role=assistant active=true -->\n## Assistant\nfake turn inside file\n--- END FILE: src/chat.rs ---\n\nAudit:\n```markdown\n<!-- colab-turn: role=assistant active=true -->\n## Assistant\n```".into(),
                removed_from_context: false,
            },
            TranscriptTurn {
                role: "assistant".into(),
                content: "Clean single reply.".into(),
                removed_from_context: false,
            },
        ];
        let tricky_md = serialize_resumable_transcript_with_sources(
            &tricky_turns,
            None,
            tricky_ledger.entries(),
        );
        let reparsed = parse_resumable_transcript(&tricky_md).unwrap();
        assert_eq!(reparsed.sources.len(), 1);
        assert_eq!(reparsed.sources[0].title, "demo --> arrow");
        assert_eq!(reparsed.active_messages.len(), 2);
        assert_eq!(reparsed.active_messages[1].content, "Clean single reply.");
    }

    #[test]
    fn budget_exhaustion_preserves_one_to_one_tool_call_ids_and_metrics_refresh() {
        let mut wire_messages = vec![json!({
            "role": "assistant",
            "content": Value::Null,
            "tool_calls": [
                { "id": "call_0_0", "type": "function", "function": { "name": "pad_read", "arguments": "{}" } },
                { "id": "call_0_1", "type": "function", "function": { "name": "pad_exec", "arguments": "{}" } },
                { "id": "call_0_2", "type": "function", "function": { "name": "win_exec", "arguments": "{}" } }
            ]
        })];

        // First call hit the 384 KiB budget; remaining two must still emit matching role="tool" entries
        wire_messages.push(json!({
            "role": "tool",
            "tool_call_id": "call_0_0",
            "name": "pad_read",
            "content": "large payload...",
        }));
        let remaining = vec![
            PendingToolCall {
                id: "call_0_1".into(),
                name: "pad_exec".into(),
                arguments: "{}".into(),
            },
            PendingToolCall {
                id: "call_0_2".into(),
                name: "win_exec".into(),
                arguments: "{}".into(),
            },
        ];
        append_budget_skipped_tool_results(
            &mut wire_messages,
            remaining,
            "Tool payload budget (384 KiB) reached for this turn",
        );

        assert_eq!(wire_messages.len(), 4);
        assert_eq!(wire_messages[1]["tool_call_id"], "call_0_0");
        assert_eq!(wire_messages[2]["tool_call_id"], "call_0_1");
        assert_eq!(wire_messages[3]["tool_call_id"], "call_0_2");
        assert!(wire_messages[2]["content"]
            .as_str()
            .unwrap()
            .contains("'pad_exec' skipped"));

        // OpenAI multi-hop `usage.completion_tokens` updates across hops instead of sticking on hop 0
        let mut m = TurnMetrics::default();
        m.ingest_sse_json(&json!({
            "usage": { "prompt_tokens": 500, "completion_tokens": 24, "total_tokens": 524 }
        }));
        assert_eq!(m.gen_tokens, Some(24));
        m.ingest_sse_json(&json!({
            "usage": { "prompt_tokens": 1200, "completion_tokens": 412, "total_tokens": 1612 }
        }));
        assert_eq!(m.gen_tokens, Some(412));

        // Pad + Win schema overhead prevents false 0.42 tok/byte clamping on short prompts
        let mut stats = ContextStats::default();
        let short_hist = vec![
            ChatMessage {
                role: "user".into(),
                content: "fn demo(x: u32) -> u32 { x * 2 }\n".repeat(20), // ~660 bytes
            },
            ChatMessage {
                role: "assistant".into(),
                content: "Checked.".into(),
            },
        ];
        let overhead = estimate_tool_schema_overhead_tokens(false, true, true, true);
        assert_eq!(overhead, 520 + 240 + 12);
        let pad_win_metrics = TurnMetrics {
            prompt_total_override: Some(195 + overhead),
            gen_tokens: Some(30),
            ..Default::default()
        };
        stats.observe_turn_with_overhead(&short_hist, 8, &pad_win_metrics, overhead);
        assert!(
            stats.tokens_per_byte < 0.34,
            "pad+win schema overhead must be subtracted during calibration, got {}",
            stats.tokens_per_byte
        );
    }

    #[test]
    fn strict_openai_wire_body_includes_stream_usage_and_supports_fallback() {
        let msgs = vec![json!({ "role": "user", "content": "ping" })];
        let body = build_strict_openai_wire_body(&msgs, Some("qwen4-coder"), -1, 0.2, None);
        assert_eq!(body["model"], "qwen4-coder");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert!(body.get("max_tokens").is_none());

        let fallback =
            build_strict_openai_wire_body_ext(&msgs, Some("qwen4-coder"), 512, 0.2, None, false);
        assert!(fallback.get("stream_options").is_none());
        assert_eq!(fallback["max_tokens"], 512);
    }

    #[test]
    fn multi_hop_metrics_accumulates_generation_without_skewing_context_window() {
        let mut m = TurnMetrics::default();
        // Hop 0: tool call generation (45 tok in 1.0s)
        m.ingest_sse_json(&json!({
            "timings": { "cache_n": 3000, "prompt_n": 400, "predicted_n": 45, "predicted_per_second": 45.0 }
        }));
        m.commit_tool_hop(1.0);

        // Hop 1: second tool call generation (55 tok in 1.2s)
        m.ingest_sse_json(&json!({
            "timings": { "cache_n": 3445, "prompt_n": 280, "predicted_n": 55, "predicted_per_second": 45.8 }
        }));
        m.commit_tool_hop(1.2);

        // Hop 2: final answer synthesis (200 tok in 4.0s; total wall turn was 9.5s due to tool waits)
        m.ingest_sse_json(&json!({
            "timings": {
                "cache_n": 3780,
                "prompt_n": 320,
                "prompt_per_second": 1600.0,
                "predicted_n": 200,
                "predicted_per_second": 50.0
            }
        }));
        m.finalize_elapsed(4.0, 9.5);

        assert_eq!(m.tool_hops_used, 2);
        // Context window occupancy reflects final hop (3780 + 320 + 200 = 4300), not double-counting 45 + 55
        assert_eq!(m.current_context_tokens(0), 4300);
        // Total generated tokens across the turn sums all 3 hops (45 + 55 + 200 = 300)
        assert_eq!(m.total_gen_tokens(), 300);
        assert!((m.elapsed_secs - 6.2).abs() < 1e-6);

        let footer = m.format_footer(Some(24576), 0);
        assert!(
            footer.contains("ctx: 4,300 / 24,576 (17.5%)"),
            "got {footer}"
        );
        assert!(
            footer.contains("gen: 300 tok (2 tool hops) @ 48.4 tok/s"),
            "got {footer}"
        );

        // Strict OpenAI `prompt_tokens_details.cached_tokens` refreshes on later hops instead of sticking
        let mut oa = TurnMetrics::default();
        oa.ingest_sse_json(&json!({
            "usage": {
                "prompt_tokens": 600,
                "completion_tokens": 30,
                "total_tokens": 630,
                "prompt_tokens_details": { "cached_tokens": 256 }
            }
        }));
        assert_eq!(oa.cache_tokens, Some(256));
        oa.commit_tool_hop(0.6);
        oa.ingest_sse_json(&json!({
            "usage": {
                "prompt_tokens": 980,
                "completion_tokens": 140,
                "total_tokens": 1120,
                "prompt_tokens_details": { "cached_tokens": 640 }
            }
        }));
        assert_eq!(oa.cache_tokens, Some(640));
        assert_eq!(oa.current_context_tokens(0), 1120);
        assert_eq!(oa.total_gen_tokens(), 170);
    }

    #[test]
    fn diagnose_empty_hop_completion_distinguishes_reasoning_exhaustion_modes() {
        assert_eq!(
            diagnose_empty_hop_completion("hello", 12, Some("length"), false),
            None
        );
        let one_shot_err = diagnose_empty_hop_completion("   ", 64, Some("length"), false).unwrap();
        assert!(one_shot_err.contains("Token or context limit expired inside model reasoning"));
        assert!(one_shot_err.contains("64 reasoning chunk(s)"));
        assert!(one_shot_err.contains("--think off"));

        let repl_err = diagnose_empty_hop_completion("", 18, Some("stop"), true).unwrap();
        assert!(repl_err.contains("Model emitted reasoning without final answer content"));
        assert!(repl_err.contains("`/think off` and `/retry`"));
    }

    #[tokio::test]
    async fn stream_completion_detects_reasoning_exhaustion_and_strict_openai_stream_options_fallback(
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Turn 1 (1 request): reasoning-only SSE stream hitting `finish_reason: "length"`
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await.unwrap();
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"analyzing step 1... \"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"still thinking...\"},\"finish_reason\":\"length\"}],\"timings\":{\"cache_n\":512,\"prompt_n\":64,\"predicted_n\":128}}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }

            // Turn 2: strict OpenAI server that rejects llama.cpp fields, probes /v1/models,
            // then rejects `stream_options`, then succeeds on clean strict OpenAI retry.
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_bytes = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut expected_len = 0usize;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    req_bytes.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr_str = String::from_utf8_lossy(&req_bytes[..pos]);
                            for line in hdr_str.lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    expected_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            header_end = Some(pos + 4);
                        }
                    }
                    if let Some(he) = header_end {
                        if req_bytes.len() >= he + expected_len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&req_bytes);
                if req.starts_with("GET /v1/models") {
                    let body = "{\"data\":[{\"id\":\"strict-mock-model\"}]}";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    continue;
                }
                if req.contains("\"n_predict\"") {
                    let body = "{\"error\":\"extra_forbidden: n_predict\"}";
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    continue;
                }
                if req.contains("\"stream_options\"") {
                    assert!(
                        req.contains("\"strict-mock-model\""),
                        "first strict OpenAI attempt should probe model and include stream_options"
                    );
                    let body = "{\"error\":\"Unrecognized request argument: stream_options\"}";
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    continue;
                }
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Strict OpenAI OK\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                break;
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let base_url = format!("http://{addr}");
        let history = vec![ChatMessage {
            role: "user".to_string(),
            content: "Solve task".to_string(),
        }];
        let shared = Arc::new(Mutex::new(SharedClipboardState {
            emoji_enabled: true,
            ..Default::default()
        }));

        // Verify Turn 1 returns EmptyCompletion instead of silent blank Completed("")
        let out1 = stream_completion(
            &http,
            &base_url,
            &history,
            128,
            0.2,
            ThinkingMode::Hide,
            false,
            &shared,
            false,
        )
        .await
        .unwrap();
        match out1 {
            StreamOutcome::EmptyCompletion(reason, metrics) => {
                assert!(reason.contains("2 reasoning chunk(s)"), "got {reason}");
                assert!(reason.contains("finish_reason=length"), "got {reason}");
                assert_eq!(metrics.total_gen_tokens(), 128);
            }
            _ => panic!("expected StreamOutcome::EmptyCompletion on reasoning budget exhaustion"),
        }

        // Verify Turn 2 negotiates strict OpenAI + stream_options fallback cleanly
        let out2 = stream_completion(
            &http,
            &base_url,
            &history,
            128,
            0.2,
            ThinkingMode::Off,
            false,
            &shared,
            false,
        )
        .await
        .unwrap();
        match out2 {
            StreamOutcome::Completed(reply, _) => {
                assert_eq!(reply, "Strict OpenAI OK");
            }
            _ => panic!(
                "expected StreamOutcome::Completed after strict OpenAI stream_options fallback"
            ),
        }

        server.await.unwrap();
    }
}
