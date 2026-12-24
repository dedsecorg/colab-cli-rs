#[allow(unused_imports)]
use crate::auth::{
    self, clear_oauth_token_for_account, fetch_tokeninfo, get_access_token_for_account,
    get_secret_from_keyring, has_keyring_token_for_account, list_global_secrets,
    list_secrets_for_account, load_effective_secrets_for_account, login_oauth_account,
    quota_project_for_account, remove_secret_value, resolve_account_identifier,
    resolve_active_account, set_secret_value, AuthProvider, ResolvedAccount,
};
#[allow(unused_imports)]
use crate::client::{
    self, format_usage_report, hardware_label, shape_display_label, Accelerator, AllocationTarget,
    AssignPolicy, ColabClient, ContentsClient, HttpStatusError, Variant,
};
#[allow(unused_imports)]
use crate::runtime::{
    self, exit_code_from_outputs, is_terminal_error, is_unauthorized_error, render_output_item,
    select_attachable_kernel, ColabRuntime,
};
#[allow(unused_imports)]
use crate::state::{self, HistoryLogger, SessionState, SettingsStore, StateStore, DEFAULT_USER_ID};
#[allow(unused_imports)]
use crate::{browse, chat, pad, ssh, update};
#[allow(unused_imports)]
use anyhow::{Context, Result};
#[allow(unused_imports)]
use chrono::{Duration, Local, Utc};
#[allow(unused_imports)]
use clap::{CommandFactory, Parser, Subcommand};
#[allow(unused_imports)]
use regex::Regex;
#[allow(unused_imports)]
use reqwest::{Client, StatusCode};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use sha2::{Digest, Sha256};
#[allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[allow(unused_imports)]
use std::fs;
#[allow(unused_imports)]
use std::io::{self, IsTerminal, Read, Write};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::process::Command;
#[allow(unused_imports)]
use uuid::Uuid;

use crate::cli::*;
use crate::context::*;

pub(crate) async fn run(ctx: &AppContext, command: Commands) -> Result<()> {
    match command {
        Commands::Ssh {
            session,
            proxy_mode,
            identity,
            hardware,
            rm,
            force,
            ssh_mode,
            cmd,
        } => {
            if proxy_mode && !cmd.is_empty() {
                eprintln!("[colab] --proxy-mode takes no command.");
                std::process::exit(2);
            }

            // 1. Remote one-off command mode: `colab ssh [-s S] -- CMD`
            if !cmd.is_empty() {
                let name = ctx.resolve_session_name(session.as_deref()).await?;
                let s = ctx.require_fresh_session(&name).await?;
                if force {
                    ssh::kill_stale_sshd(ctx.http.clone(), &s).await;
                }
                if hardware.allocation_options_set() {
                    eprintln!(
                       "[colab] Allocation flags ignored: they only apply to a newly created runtime."
                   );
                }
                if rm {
                    eprintln!("[colab] --rm ignored with -- CMD.");
                }
                let proxy_cmd = ssh::build_proxy_command_line_ext(
                    &s.name,
                    identity.as_deref(),
                    "cmd",
                    ctx.auth_provider,
                    ctx.config_override.as_deref(),
                    &ctx.proxy_forward_flags_for_session(Some(&s)),
                )?;
                let code = ssh::spawn_remote_cmd_ssh(&proxy_cmd, identity.as_deref(), &cmd);
                std::process::exit(code);
            }

            // 2. OpenSSH ProxyCommand WebSocket-stdio bridge mode (`--proxy-mode`)
            if proxy_mode {
                auth::set_noninteractive_mode(true);
                let (s, created) = if ssh_mode == "cmd" {
                    let name = ctx.resolve_session_name(session.as_deref()).await?;
                    (ctx.require_fresh_session(&name).await?, false)
                } else if let Some(ref req_name) = session {
                    state::validate_session_name(req_name)?;
                    if ctx.store.get(req_name).is_none() {
                        let created_s = ctx
                            .create_session(req_name.clone(), &hardware, Some("ssh"))
                            .await?;
                        (created_s, true)
                    } else {
                        (ctx.require_fresh_session(req_name).await?, false)
                    }
                } else {
                    let name = ctx.resolve_session_name(None).await?;
                    (ctx.require_fresh_session(&name).await?, false)
                };

                if (hardware.allocation_options_set()) && !created && ssh_mode != "cmd" {
                    eprintln!(
                       "[colab] Allocation flags ignored: they only apply to a newly created runtime."
                   );
                }
                if force {
                    ssh::kill_stale_sshd(ctx.http.clone(), &s).await;
                }

                let pubkey = match ssh::resolve_pubkey(identity.as_deref()) {
                    Ok(pk) => pk,
                    Err(code) => std::process::exit(code),
                };
                let ws_url = ssh::build_ssh_ws_url(&s, &ssh_mode)?;
                let bridge_code = ssh::run_proxy_bridge(&ws_url, &pubkey).await;

                if rm {
                    let _ = ctx.stop_one(&s.name, &s, "ssh_rm").await;
                }
                std::process::exit(bridge_code);
            }

            // 3. Interactive SSH shell (`colab ssh`)
            let has_account_sessions = ctx.store.list().values().any(|st| {
                st.effective_account()
                    .eq_ignore_ascii_case(&ctx.active_account.alias)
            });
            let (s, created) = if session.is_none() && !has_account_sessions {
                let name = Uuid::new_v4().simple().to_string()[..6].to_string();
                let created_s = ctx.create_session(name, &hardware, Some("ssh")).await?;
                (created_s, true)
            } else {
                let name = ctx.resolve_session_name(session.as_deref()).await?;
                (ctx.require_fresh_session(&name).await?, false)
            };

            if (hardware.allocation_options_set()) && !created {
                eprintln!(
                    "[colab] Allocation flags ignored: they only apply to a newly created runtime."
                );
            }
            if rm && !created {
                eprintln!(
                   "[colab] --rm ignored: only a runtime auto-created by `colab ssh` is removed on exit."
               );
            }
            if force {
                ssh::kill_stale_sshd(ctx.http.clone(), &s).await;
            }

            // Fail fast on missing SSH key before spawning ssh.exe
            if let Err(code) = ssh::resolve_pubkey(identity.as_deref()) {
                std::process::exit(code);
            }

            let proxy_cmd = ssh::build_proxy_command_line_ext(
                &s.name,
                identity.as_deref(),
                "interactive",
                ctx.auth_provider,
                ctx.config_override.as_deref(),
                &ctx.proxy_forward_flags_for_session(Some(&s)),
            )?;
            let exit_code = ssh::spawn_interactive_ssh(&proxy_cmd, identity.as_deref());

            if created && rm {
                let _ = ctx.stop_one(&s.name, &s, "ssh_rm").await;
            }
            std::process::exit(exit_code);
        }
        Commands::Chat {
            session,
            identity,
            port,
            remote_port,
            system,
            prompt,
            max_tokens,
            temperature,
            preset_dir,
            no_preset,
            max_attach_bytes,
            resume,
            endpoint,
            think,
            web,
            dev,
        } => {
            let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

            let (chosen, refreshed) = if endpoint.is_some() {
                (None, Vec::new())
            } else {
                if let Some(ref sname) = session {
                    state::validate_session_name(sname)?;
                }
                let refreshed = ctx.list_fresh_sessions().await;
                let picked = chat::pick_or_bootstrap_session(
                    &refreshed,
                    session.as_deref(),
                    &workspace_root,
                )?;
                (picked, refreshed)
            };

            let (chosen_session_obj, pad_kernel) = match chosen.as_deref() {
                Some(sn) => {
                    let existing = refreshed.into_iter().find(|s| s.name == sn);
                    let resolved = match existing {
                        Some(s) => Some(s),
                        None => ctx
                            .get_fresh_session(sn, true)
                            .await
                            .ok()
                            .flatten()
                            .or_else(|| ctx.store.get(sn)),
                    };
                    let pk = resolved.as_ref().map(|s| {
                        pad::PadKernelParams::for_scratchpad(
                            ctx.http.clone(),
                            &s.name,
                            &s.url,
                            &s.token,
                        )
                    });
                    (resolved, pk)
                }
                None => (None, None),
            };
            let chat_proxy_flags = ctx.proxy_forward_flags_for_session(chosen_session_obj.as_ref());
            async {
                let ka_session = chosen.clone();
                let ka_kernel = pad_kernel.clone();
                let chat_fut = chat::run_chat_with_pad_kernel(
                    chat::ChatOptions {
                        identity,
                        port,
                        remote_port,
                        system,
                        prompt,
                        max_tokens,
                        temperature,
                        preset_dir,
                        no_preset,
                        max_attach_bytes,
                        resume,
                        endpoint,
                        think,
                        web,
                        dev,
                        proxy_flags: chat_proxy_flags,
                    },
                    chosen.as_deref(),
                    ctx.auth_provider,
                    ctx.config_override.as_deref(),
                    &workspace_root,
                    pad_kernel,
                );
                let keepalive_fut = async {
                    if !pad::is_runtime_keepalive_enabled() {
                        std::future::pending::<()>().await;
                    }
                    match (ka_session.as_deref(), ka_kernel.as_ref()) {
                        (Some(sn), Some(kp)) => {
                            let seed_url = kp.url.clone();
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            if let Ok(Some(fresh)) = ctx.get_fresh_session(sn, true).await {
                                pad::update_live_session_creds(
                                    sn,
                                    &seed_url,
                                    &fresh.url,
                                    &fresh.token,
                                );
                            }
                            let _ = pad::touch_runtime_keepalive(sn, kp).await;
                            let mut tick =
                                tokio::time::interval(std::time::Duration::from_secs(240));
                            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            let _ = tick.tick().await;
                            loop {
                                tick.tick().await;
                                if let Ok(Some(fresh)) = ctx.get_fresh_session(sn, true).await {
                                    pad::update_live_session_creds(
                                        sn,
                                        &seed_url,
                                        &fresh.url,
                                        &fresh.token,
                                    );
                                }
                                let _ = pad::touch_runtime_keepalive(sn, kp).await;
                            }
                        }
                        _ => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    res = chat_fut => res,
                    _ = keepalive_fut => unreachable!(),
                }
            }
            .await?;
        }
        _ => unreachable!("routed by run_async"),
    }
    Ok(())
}
