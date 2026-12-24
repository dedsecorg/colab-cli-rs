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

/// Resolves a transcript target (`None` / `"latest"`, bare name `"refactor"`, or explicit path)
/// inside `<workspace_root>/.colab/transcripts/`.
pub(super) fn resolve_transcript_path(workspace_root: &Path, arg: Option<&str>) -> PathBuf {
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

#[cfg(test)]
pub(super) fn serialize_resumable_transcript(
    turns: &[TranscriptTurn],
    user_system_override: Option<&str>,
) -> String {
    serialize_resumable_transcript_with_sources(turns, user_system_override, &[])
}

/// Serializes the session into human-readable, losslessly resumable Markdown (including in-RAM SourceLedger metadata).
/// Stores only the user's custom `/system` override (never duplicating `.colab/context`, which reloads fresh at index 0).
pub(super) fn serialize_resumable_transcript_with_sources(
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
pub(super) fn parse_resumable_transcript(markdown: &str) -> Result<LoadedTranscript> {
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

pub(super) fn save_transcript_from_shared(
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
pub(super) fn split_attachments_from_user_prompt(raw: &str) -> (usize, &str) {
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
pub(super) fn render_resumed_scrollback(
    turns: &[TranscriptTurn],
    max_turns: Option<usize>,
) -> String {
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
