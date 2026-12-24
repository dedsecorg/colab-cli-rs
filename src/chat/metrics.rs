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

impl TurnMetrics {
    pub(super) fn ingest_sse_json(&mut self, val: &Value) {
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

    pub(super) fn commit_tool_hop(&mut self, hop_gen_secs: f64) {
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

    pub(super) fn finalize_elapsed(&mut self, last_hop_gen_secs: f64, fallback_turn_secs: f64) {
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

    pub(super) fn last_hop_gen_tokens(&self) -> u64 {
        self.gen_tokens.unwrap_or(self.emitted_chunks)
    }

    pub(super) fn total_gen_tokens(&self) -> u64 {
        self.prior_hops_gen_tokens
            .saturating_add(self.last_hop_gen_tokens())
    }

    pub(super) fn prompt_tokens_only(&self) -> Option<u64> {
        if let (Some(c), Some(p)) = (self.cache_tokens, self.prompt_eval_tokens) {
            return Some(c + p);
        }
        self.prompt_total_override
    }

    pub(super) fn current_context_tokens(&self, history_chars_fallback: usize) -> u64 {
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

    pub(super) fn format_footer(
        &self,
        max_ctx: Option<u64>,
        history_chars_fallback: usize,
    ) -> String {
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

pub(super) fn format_u64_commas(mut n: u64) -> String {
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

pub(super) fn parse_max_ctx_from_props_or_slots(val: &Value) -> Option<u64> {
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

pub(super) async fn fetch_server_max_context(http: &Client, base_url: &str) -> Option<u64> {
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

pub(super) const AUTO_TRIM_THRESHOLD_RATIO: f64 = 0.95;

pub(super) fn estimate_tool_schema_overhead_tokens(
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
    pub(super) fn estimate_tokens(&self, bytes: usize) -> u64 {
        if bytes == 0 {
            return 0;
        }
        ((bytes as f64) * self.tokens_per_byte).ceil() as u64
    }

    pub(super) fn estimate_message_tokens(&self, msg: &ChatMessage) -> u64 {
        // Account for ChatML / role framing overhead (~6 tokens per message)
        self.estimate_tokens(msg.content.len()) + 6
    }

    pub(super) fn estimate_history_tokens(&self, history: &[ChatMessage]) -> u64 {
        history
            .iter()
            .map(|m| self.estimate_message_tokens(m))
            .sum()
    }

    #[allow(dead_code)]
    pub(super) fn observe_turn(
        &mut self,
        history_after_reply: &[ChatMessage],
        reply_bytes: usize,
        metrics: &TurnMetrics,
        web_enabled: bool,
    ) {
        let overhead = estimate_tool_schema_overhead_tokens(web_enabled, false, false, false);
        self.observe_turn_with_overhead(history_after_reply, reply_bytes, metrics, overhead);
    }

    pub(super) fn observe_turn_with_overhead(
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
pub(super) fn mark_trimmed_in_transcript(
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
pub(super) fn auto_trim_history_for_budget(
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

pub(super) fn render_ctx_report(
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

pub(super) fn diagnose_empty_hop_completion(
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
