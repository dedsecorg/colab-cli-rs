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

pub fn is_emoji_char(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x200D
            | 0x20E3
            | 0x203C
            | 0x2049
            | 0x231A..=0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23FA
            | 0x24C2
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0xFE0E..=0xFE0F
            | 0x1F000..=0x1F2FF
            | 0x1F300..=0x1FAFF
            | 0xE0020..=0xE007F
    )
}

#[derive(Debug, Clone)]
pub struct EmojiStreamFilter {
    last_emitted_space_or_bol: bool,
    just_stripped_emoji: bool,
}

impl Default for EmojiStreamFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl EmojiStreamFilter {
    pub fn new() -> Self {
        Self {
            last_emitted_space_or_bol: true,
            just_stripped_emoji: false,
        }
    }

    pub fn filter_chunk(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        for c in chunk.chars() {
            if is_emoji_char(c) {
                self.just_stripped_emoji = true;
                continue;
            }
            if self.just_stripped_emoji && self.last_emitted_space_or_bol && c == ' ' {
                self.just_stripped_emoji = false;
                continue;
            }
            self.just_stripped_emoji = false;
            self.last_emitted_space_or_bol = matches!(c, ' ' | '\t' | '\n' | '\r');
            out.push(c);
        }
        out
    }
}

pub fn strip_emojis(text: &str) -> String {
    let mut f = EmojiStreamFilter::new();
    f.filter_chunk(text)
}

pub fn filter_sse_chunk_emojis(
    v: &mut Value,
    think_filter: &mut EmojiStreamFilter,
    content_filter: &mut EmojiStreamFilter,
) {
    let Some(choices) = v.get_mut("choices").and_then(Value::as_array_mut) else {
        return;
    };
    for choice in choices {
        for container_key in ["delta", "message"] {
            let Some(obj) = choice.get_mut(container_key).and_then(Value::as_object_mut) else {
                continue;
            };
            for think_key in ["reasoning_content", "reasoning"] {
                if let Some(slot) = obj.get_mut(think_key) {
                    if let Some(raw) = slot.as_str() {
                        if !raw.is_empty() {
                            let clean = think_filter.filter_chunk(raw);
                            if clean.is_empty() {
                                *slot = Value::Null;
                            } else {
                                *slot = Value::String(clean);
                            }
                        }
                    }
                }
            }
            if let Some(slot) = obj.get_mut("content") {
                if let Some(raw) = slot.as_str() {
                    if !raw.is_empty() {
                        let clean = content_filter.filter_chunk(raw);
                        if clean.is_empty() {
                            *slot = Value::Null;
                        } else {
                            *slot = Value::String(clean);
                        }
                    }
                }
            }
        }
    }
}

pub fn is_known_chat_slash_cmd(word_lower: &str) -> bool {
    matches!(
        word_lower,
        "/pad"
            | "/win"
            | "/dev"
            | "/update"
            | "/emoji"
            | "/emojis"
            | "/hops"
            | "/web"
            | "/think"
            | "/ctx"
            | "/sources"
            | "/note"
            | "/pinned"
            | "/clear"
            | "/history"
            | "/transcript"
            | "/resume"
            | "/endpoint"
            | "/retry"
            | "/save"
            | "/copy"
            | "/paste"
            | "/attach"
            | "/system"
            | "/help"
            | "/?"
            | "/exit"
            | "/quit"
    )
}

fn line_known_slash_cmd(line: &str) -> Option<String> {
    let t = line.trim_start();
    if !t.starts_with('/') {
        return None;
    }
    let word = t
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if is_known_chat_slash_cmd(&word) {
        Some(word)
    } else {
        None
    }
}

fn is_inline_chainable_slash_segment(seg: &str) -> bool {
    let t = seg.trim();
    let Some(cmd) = line_known_slash_cmd(t) else {
        return false;
    };
    if matches!(cmd.as_str(), "/system" | "/note") {
        return false;
    }
    if matches!(cmd.as_str(), "/pad" | "/win") {
        let sub = t
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_ascii_lowercase();
        if sub == "run" {
            return false;
        }
    }
    true
}

fn split_inline_chained_segment(seg: &str, single_line: bool) -> Vec<String> {
    let chars: Vec<char> = seg.chars().collect();
    let n = chars.len();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    let mut paren_depth: usize = 0;

    while i < n {
        let ch = chars[i];
        if esc {
            esc = false;
            i += 1;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            esc = true;
            i += 1;
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '(' {
                paren_depth = paren_depth.saturating_add(1);
            } else if ch == ')' {
                paren_depth = paren_depth.saturating_sub(1);
            } else if paren_depth == 0 {
                // Explicit `;;` queue separator (ignored inside `for (;;)` by paren_depth == 0 + boundary check)
                if ch == ';'
                    && i + 1 < n
                    && chars[i + 1] == ';'
                    && !(i + 2 < n && chars[i + 2] == ';')
                {
                    let prev_ws = i == 0 || chars[i - 1].is_whitespace();
                    let next_ws = i + 2 >= n || chars[i + 2].is_whitespace();
                    let right_preview: String = chars[(i + 2)..].iter().collect();
                    if prev_ws || next_ws || line_known_slash_cmd(&right_preview).is_some() {
                        let piece: String = chars[start..i].iter().collect();
                        let clean = piece.trim();
                        if !clean.is_empty() {
                            parts.push(clean.to_string());
                        }
                        i += 2;
                        start = i;
                        continue;
                    }
                }
                if single_line {
                    let left_now: String = chars[start..i].iter().collect();
                    if is_inline_chainable_slash_segment(&left_now) {
                        if ch == ';' && !(i + 1 < n && chars[i + 1] == ';') {
                            let clean = left_now.trim();
                            if !clean.is_empty() {
                                parts.push(clean.to_string());
                            }
                            i += 1;
                            start = i;
                            continue;
                        }
                        if ch == '&' && i + 1 < n && chars[i + 1] == '&' {
                            let prev_ws = i > start && chars[i - 1].is_whitespace();
                            let next_ws = i + 2 < n && chars[i + 2].is_whitespace();
                            let right_preview: String = chars[(i + 2)..].iter().collect();
                            if (prev_ws && next_ws)
                                || line_known_slash_cmd(&right_preview).is_some()
                            {
                                let clean = left_now.trim();
                                if !clean.is_empty() {
                                    parts.push(clean.to_string());
                                }
                                i += 2;
                                start = i;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }

    let tail: String = chars[start..].iter().collect();
    let clean_tail = tail.trim();
    if !clean_tail.is_empty() {
        parts.push(clean_tail.to_string());
    }
    parts
}

pub fn expand_chat_command_batch(input: &str) -> Vec<String> {
    let norm = input.replace("\r\n", "\n");
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut raw_blocks: Vec<(String, bool)> = Vec::new();
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut cur_single_line_slash = false;
    let mut in_fence: Option<&'static str> = None;

    for line in trimmed.split('\n') {
        let lt = line.trim_start();
        let fence_marker = if lt.starts_with("```") {
            Some("```")
        } else if lt.starts_with("~~~") {
            Some("~~~")
        } else {
            None
        };

        if in_fence.is_none() {
            if lt.trim() == ";;" {
                if !cur_lines.is_empty() {
                    let joined = cur_lines.join("\n");
                    let single = cur_lines.len() == 1;
                    if !joined.trim().is_empty() {
                        raw_blocks.push((joined, single));
                    }
                    cur_lines.clear();
                }
                cur_single_line_slash = false;
                continue;
            }
            if let Some(cmd) = line_known_slash_cmd(lt) {
                if !cur_lines.is_empty() {
                    let joined = cur_lines.join("\n");
                    let single = cur_lines.len() == 1;
                    if !joined.trim().is_empty() {
                        raw_blocks.push((joined, single));
                    }
                    cur_lines.clear();
                }
                cur_lines.push(lt.trim_end());
                cur_single_line_slash = cmd != "/system";
                continue;
            }
            if cur_single_line_slash {
                let joined = cur_lines.join("\n");
                if !joined.trim().is_empty() {
                    raw_blocks.push((joined, true));
                }
                cur_lines.clear();
                cur_single_line_slash = false;
                if lt.trim().is_empty() {
                    continue;
                }
            }
        }

        if let Some(m) = fence_marker {
            match in_fence {
                None => in_fence = Some(m),
                Some(active) if active == m => in_fence = None,
                Some(_) => {}
            }
        }
        cur_lines.push(line);
    }

    if !cur_lines.is_empty() {
        let joined = cur_lines.join("\n");
        let single = cur_lines.len() == 1;
        if !joined.trim().is_empty() {
            raw_blocks.push((joined, single));
        }
    }

    let mut out = Vec::new();
    for (blk, is_single) in raw_blocks {
        if blk.contains("```") || blk.contains("~~~") {
            let clean = blk.trim();
            if !clean.is_empty() {
                out.push(clean.to_string());
            }
        } else {
            out.extend(split_inline_chained_segment(&blk, is_single));
        }
    }
    out
}

pub fn split_multiline_leading_slash_cmd(input: &str) -> Option<(String, String)> {
    let items = expand_chat_command_batch(input);
    if items.len() < 2 {
        return None;
    }
    let first = items[0].clone();
    if items.len() == 2 {
        return Some((first, items[1].clone()));
    }
    let mut rest = String::new();
    for (idx, item) in items[1..].iter().enumerate() {
        if idx > 0 {
            if line_known_slash_cmd(item).is_some() {
                rest.push('\n');
            } else {
                rest.push_str("\n;;\n");
            }
        }
        rest.push_str(item);
    }
    Some((first, rest))
}
