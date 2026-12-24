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

pub(super) fn drain_sse_lines(sse_buf: &mut Vec<u8>, flush_eof: bool) -> Vec<String> {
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

pub(super) fn append_budget_skipped_tool_results<I>(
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
pub(super) fn build_strict_openai_wire_body(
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

pub(super) fn build_strict_openai_wire_body_ext(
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

pub(super) async fn probe_endpoint_model_id(http: &Client, base_url: &str) -> Option<String> {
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
pub(super) struct PendingToolCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) arguments: String,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_completion(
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
