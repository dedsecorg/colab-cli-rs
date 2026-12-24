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
pub(super) fn has_queued_paste_keydown() -> bool {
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
pub(super) fn normalize_endpoint_base_url(raw: &str) -> Result<String> {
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
