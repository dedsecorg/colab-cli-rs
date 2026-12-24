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

                if try_handle_repl_slash_command(
                    trimmed,
                    ReplSlashCtx {
                        rl: &mut rl,
                        http: &http,
                        workspace_root,
                        config_override,
                        session_name,
                        pad_kernel: &pad_kernel,
                        active_preset_dir: &active_preset_dir,
                        pinned_block: &pinned_block,
                        pinned_files,
                        pinned_bytes,
                        attach_budget,
                        shared_clip: &shared_clip,
                        pending_pasted_lines: &mut pending_pasted_lines,
                        history: &mut history,
                        ctx_stats: &mut ctx_stats,
                        pending_attachment: &mut pending_attachment,
                        configured_tool_hops: &mut configured_tool_hops,
                        emoji_enabled: &mut emoji_enabled,
                        win_exec_enabled: &mut win_exec_enabled,
                        win_timeout_secs: &mut win_timeout_secs,
                        dev_mode_enabled: &mut dev_mode_enabled,
                        dev_root_enabled: &mut dev_root_enabled,
                        pad_auto_enabled: &mut pad_auto_enabled,
                        active_pad_transport: &mut active_pad_transport,
                        thinking_mode: &mut thinking_mode,
                        user_system_override: &mut user_system_override,
                        _tunnel_guard: &mut _tunnel_guard,
                        active_local_pad_port: &mut active_local_pad_port,
                        using_custom_endpoint: &mut using_custom_endpoint,
                        active_base_url: &mut active_base_url,
                        server_max_ctx: &mut server_max_ctx,
                        backend_offline: &mut backend_offline,
                        last_failed_user_msg: &mut last_failed_user_msg,
                    },
                )
                .await
                {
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
