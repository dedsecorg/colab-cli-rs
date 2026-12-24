use super::*;
use rustyline::completion::Completer;
use rustyline::history::DefaultHistory;
use serde_json::json;
use std::fs;
use std::path::Path;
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
