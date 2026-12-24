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
use crate::helpers::*;

pub(crate) async fn run(ctx: &AppContext, command: Commands) -> Result<()> {
    match command {
        Commands::New { session, hardware } => {
            let name =
                session.unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..6].to_string());
            state::validate_session_name(&name)?;
            if ctx.get_fresh_session(&name, true).await?.is_some() {
                anyhow::bail!(
                    "Session '{name}' already exists and is active. Stop it first with 'colab stop -s {name}' or choose a different session name."
                );
            }
            ctx.create_session(name, &hardware, None).await?;
            println!("[colab] Session READY.");
        }

        Commands::Attach {
            endpoint,
            session,
            json: want_json,
        } => {
            if let Some(ref sname) = session {
                state::validate_session_name(sname)?;
            }
            let (local_acc, assignments) = ctx.sync_sessions().await?;
            if assignments.is_empty() {
                anyhow::bail!(
                    "No active remote Colab runtimes found on account '{}'.",
                    ctx.active_account.alias
                );
            }

            let target = match endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(q) => match client::resolve_untracked_assignment_query(&assignments, q) {
                    Ok(Some(found)) => found.clone(),
                    Ok(None) => anyhow::bail!(
                        "No active remote runtime matching '{q}' found on account '{}'.",
                        ctx.active_account.alias
                    ),
                    Err(ambiguous) => anyhow::bail!(
                        "Ambiguous runtime prefix '{q}'; matches: {}",
                        ambiguous.join(", ")
                    ),
                },
                None => {
                    let untracked = client::filter_untracked_assignments(
                        &assignments,
                        local_acc.values().map(|s| s.endpoint.as_str()),
                    );
                    match untracked.len() {
                        1 => untracked[0].clone(),
                        0 if assignments.len() == 1 => assignments[0].clone(),
                        0 => anyhow::bail!(
                            "All {} active remote runtime(s) are already tracked locally. Pass an endpoint ID or prefix to re-bind.",
                            assignments.len()
                        ),
                        _ => {
                            let eps: Vec<&str> =
                                untracked.iter().map(|a| a.endpoint.as_str()).collect();
                            anyhow::bail!(
                                "Multiple untracked remote runtimes active; specify one explicitly: {}",
                                eps.join(", ")
                            );
                        }
                    }
                }
            };

            let all_local = ctx.store.list();
            let chosen_name = match session {
                Some(explicit) => {
                    if let Some(existing) = all_local.get(&explicit) {
                        if existing.endpoint != target.endpoint {
                            anyhow::bail!(
                                "Local session name '{explicit}' is already bound to endpoint '{}'. Choose another name with `-s`.",
                                existing.endpoint
                            );
                        }
                    }
                    explicit
                }
                None => {
                    if let Some((existing_name, _)) = all_local
                        .iter()
                        .find(|(_, st)| st.endpoint == target.endpoint)
                    {
                        existing_name.clone()
                    } else {
                        let tail: String = target
                            .endpoint
                            .chars()
                            .rev()
                            .filter(|c| c.is_ascii_alphanumeric())
                            .take(6)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        let base = if tail.is_empty() {
                            format!("att-{}", &Uuid::new_v4().simple().to_string()[..6])
                        } else {
                            format!("att-{}", tail.to_ascii_lowercase())
                        };
                        if !all_local.contains_key(&base) {
                            base
                        } else {
                            format!("{base}-{}", &Uuid::new_v4().simple().to_string()[..4])
                        }
                    }
                }
            };

            let probe_rt = ColabRuntime::new(
                ctx.http.clone(),
                &target.runtime_proxy_info.url,
                &target.runtime_proxy_info.token,
                None,
                None,
            );
            let discovered_kernels = probe_rt.list_kernels().await.unwrap_or_default();
            let bound_kernel = select_attachable_kernel(&discovered_kernels).cloned();

            let account_tag = (ctx.active_account.alias != DEFAULT_USER_ID)
                .then(|| ctx.active_account.alias.clone());
            let prev = all_local.get(&chosen_name);
            let s = SessionState {
                name: chosen_name.clone(),
                token: target.runtime_proxy_info.token.clone(),
                url: target.runtime_proxy_info.url.clone(),
                endpoint: target.endpoint.clone(),
                token_expires_at: Some(target.runtime_proxy_info.expires_at()),
                variant: target.variant_name.clone(),
                accelerator: target.accelerator.clone(),
                machine_shape: target.machine_shape_name.clone(),
                kernel_id: bound_kernel
                    .as_ref()
                    .map(|k| k.id.clone())
                    .or_else(|| prev.and_then(|p| p.kernel_id.clone())),
                session_id: prev.and_then(|p| p.session_id.clone()),
                last_execution: prev.and_then(|p| p.last_execution.clone()),
                running: None,
                account: account_tag,
            };

            ctx.store.add(&s)?;
            ctx.history.log_event(
                &chosen_name,
                "session_attached",
                json!({
                    "endpoint": s.endpoint,
                    "accelerator": s.accelerator,
                    "variant": s.variant,
                    "machine_shape": s.machine_shape,
                    "kernel_id": s.kernel_id,
                    "account": s.effective_account(),
                }),
            );

            if want_json {
                let doc = json!({
                    "session": s.name,
                    "account": s.effective_account(),
                    "endpoint": s.endpoint,
                    "accelerator": s.accelerator,
                    "variant": s.variant,
                    "machine_shape": s.machine_shape,
                    "kernel_id": s.kernel_id,
                    "discovered_kernels": discovered_kernels.len(),
                });
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                println!(
                    "[colab] Attached session '{}' -> {} ({}, {}) | Kernel: {}",
                    s.name,
                    s.endpoint,
                    hardware_label(&s.accelerator),
                    shape_display_label(&s.machine_shape),
                    s.kernel_id
                        .as_deref()
                        .unwrap_or("none (will allocate on next exec)")
                );
            }
        }

        Commands::Sessions { all_accounts } => {
            let (local, assignments) = ctx.sync_sessions().await?;
            let all_tracked = ctx.store.list();
            let other_tracked: Vec<&SessionState> = if all_accounts {
                let mut v: Vec<&SessionState> = all_tracked
                    .values()
                    .filter(|s| {
                        !s.effective_account()
                            .eq_ignore_ascii_case(&ctx.active_account.alias)
                    })
                    .collect();
                v.sort_by(|a, b| a.name.cmp(&b.name));
                v
            } else {
                Vec::new()
            };

            if assignments.is_empty() && other_tracked.is_empty() {
                println!("[colab] No active sessions found on server.");
                return Ok(());
            }
            let multi_acc = ctx.settings_store.load().accounts.len() > 1 || all_accounts;
            let name_by_ep: HashMap<&str, &str> = local
                .values()
                .map(|s| (s.endpoint.as_str(), s.name.as_str()))
                .collect();
            for a in assignments {
                let name = name_by_ep.get(a.endpoint.as_str()).copied().unwrap_or("?");
                let line = format_session_line(
                    name,
                    &a.endpoint,
                    &a.accelerator,
                    &a.variant_name,
                    &a.machine_shape_name,
                    None,
                );
                if multi_acc {
                    println!("{line} | Account: {}", ctx.active_account.alias);
                } else {
                    println!("{line}");
                }
            }
            for s in other_tracked {
                let line = format_session_line(
                    &s.name,
                    &s.endpoint,
                    &s.accelerator,
                    &s.variant,
                    &s.machine_shape,
                    Some("CACHED"),
                );
                println!("{line} | Account: {}", s.effective_account());
            }
        }

        Commands::Status {
            session,
            all_accounts,
        } => {
            let (local, _) = ctx.sync_sessions().await?;
            let multi_acc = ctx.settings_store.load().accounts.len() > 1 || all_accounts;
            let print_one = |s: &SessionState| {
                let st = match &s.running {
                    Some(r) => format!("BUSY ({r})"),
                    None => "IDLE".to_string(),
                };
                let line = format_session_line(
                    &s.name,
                    &s.endpoint,
                    &s.accelerator,
                    &s.variant,
                    &s.machine_shape,
                    Some(&st),
                );
                if multi_acc {
                    println!("{line} | Account: {}", s.effective_account());
                } else {
                    println!("{line}");
                }
                if let Some((f, cell, ts)) = &s.last_execution {
                    let cell_part = cell
                        .as_deref()
                        .map(|c| format!(" | Cell: {c}"))
                        .unwrap_or_default();
                    println!("  Last Execution: {f}{cell_part} at {ts}");
                }
            };

            if let Some(target) = session {
                if let Some(s) = ctx.store.get(&target) {
                    print_one(&s);
                } else {
                    eprintln!("[colab] Session '{target}' not found.");
                    std::process::exit(1);
                }
            } else {
                let combined: Vec<SessionState> = if all_accounts {
                    let mut v: Vec<SessionState> = ctx.store.list().into_values().collect();
                    v.sort_by(|a, b| a.name.cmp(&b.name));
                    v
                } else {
                    let mut v: Vec<SessionState> = local.into_values().collect();
                    v.sort_by(|a, b| a.name.cmp(&b.name));
                    v
                };
                if combined.is_empty() {
                    println!("[colab] No active sessions.");
                } else {
                    for s in &combined {
                        print_one(s);
                    }
                }
            }
        }

        Commands::Stop { session, all } => {
            if all && session.is_some() {
                eprintln!("[colab] Cannot use --all with -s/--session.");
                std::process::exit(2);
            }
            if all {
                let (sessions, assignments) = ctx.sync_sessions().await?;
                let untracked = crate::client::filter_untracked_assignments(
                    &assignments,
                    sessions.values().map(|s| s.endpoint.as_str()),
                );
                if sessions.is_empty() && untracked.is_empty() {
                    println!("[colab] No active sessions.");
                    return Ok(());
                }
                for (name, s) in &sessions {
                    ctx.stop_one(name, s, "user_requested").await?;
                }
                if !untracked.is_empty() {
                    let client = ctx.client().await?;
                    for a in &untracked {
                        eprintln!(
                            "[colab] Stopping untracked remote session '{}' ({})...",
                            a.endpoint, a.accelerator
                        );
                        client.unassign(&a.endpoint).await?;
                    }
                }
                let total = sessions.len() + untracked.len();
                if untracked.is_empty() {
                    println!("[colab] Stopped {} session(s).", total);
                } else {
                    println!(
                        "[colab] Stopped {} session(s) ({} tracked, {} untracked).",
                        total,
                        sessions.len(),
                        untracked.len()
                    );
                }
                return Ok(());
            }

            if session.is_none() {
                let (local, assignments) = ctx.sync_sessions().await?;
                let untracked = crate::client::filter_untracked_assignments(
                    &assignments,
                    local.values().map(|s| s.endpoint.as_str()),
                );
                if local.is_empty() {
                    if untracked.is_empty() {
                        println!("[colab] No active sessions.");
                        return Ok(());
                    }
                    if untracked.len() == 1 {
                        let found = untracked[0];
                        eprintln!(
                            "[colab] Stopping untracked remote session '{}' ({})...",
                            found.endpoint, found.accelerator
                        );
                        let client = ctx.client().await?;
                        client.unassign(&found.endpoint).await?;
                        println!("[colab] Session terminated.");
                        return Ok(());
                    }
                    eprintln!(
                        "[colab] Multiple untracked remote sessions active. Specify `-s <endpoint>` or `--all`:"
                    );
                    for a in &untracked {
                        eprintln!(
                            "  {}",
                            format_session_line(
                                "?",
                                &a.endpoint,
                                &a.accelerator,
                                &a.variant_name,
                                &a.machine_shape_name,
                                None
                            )
                        );
                    }
                    std::process::exit(1);
                }
            }

            let name = match session.as_deref() {
                Some(explicit) => explicit.to_string(),
                None => ctx.resolve_session_name(None).await?,
            };
            if state::validate_session_name(&name).is_ok() {
                if let Some(s) = ctx.get_fresh_session(&name, true).await? {
                    ctx.stop_one(&name, &s, "user_requested").await?;
                    println!("[colab] Session terminated.");
                    return Ok(());
                }
            }

            let client = ctx.client().await?;
            let assignments = client.list_assignments(Some(&ctx.settings_store)).await?;
            match crate::client::resolve_untracked_assignment_query(&assignments, &name) {
                Ok(Some(found)) => {
                    eprintln!(
                        "[colab] Stopping untracked remote session '{}' ({})...",
                        found.endpoint, found.accelerator
                    );
                    client.unassign(&found.endpoint).await?;
                    let _ = ctx.store.remove_by_endpoint(&found.endpoint);
                    println!("[colab] Session terminated.");
                }
                Err(ambiguous) => {
                    eprintln!(
                        "[colab] Ambiguous session prefix '{name}'; matches: {}",
                        ambiguous.join(", ")
                    );
                    std::process::exit(1);
                }
                Ok(None) => {
                    eprintln!("[colab] Session '{name}' not found.");
                    std::process::exit(1);
                }
            }
        }

        Commands::RestartKernel { session } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let mut rt = ColabRuntime::new(
                ctx.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );
            if let Err(e) = rt.restart_kernel().await {
                match ctx.recover_401_or_prune_terminal(&s, &e).await {
                    Ok(Some(fresh)) => {
                        rt = ColabRuntime::new(
                            ctx.http.clone(),
                            &fresh.url,
                            &fresh.token,
                            fresh.kernel_id.clone(),
                            fresh.session_id.clone(),
                        );
                        rt.restart_kernel().await?;
                    }
                    Ok(None) => {
                        eprintln!(
                            "[colab] Session '{name}' appears to be lost (404/401). Cleaning up."
                        );
                        std::process::exit(1);
                    }
                    Err(()) => return Err(e),
                }
            }
            ctx.sync_runtime_kernel_state(&name, &rt)?;
        }

        Commands::Url {
            session,
            host,
            open,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let Some(s) = ctx.store.get(&name) else {
                eprintln!("[colab] Session '{name}' not found.");
                std::process::exit(1);
            };
            let backend_path = format!("/tun/m/{}", s.endpoint);
            let dbu_val = urlencoding::encode(&backend_path);
            let connect_url = format!(
                "{host}/notebooks/empty.ipynb?dbu={dbu_val}#datalabBackendUrl={host}{backend_path}"
            );
            println!("{connect_url}");
            if open {
                let _ = open::that(&connect_url);
            }
        }
        _ => unreachable!("routed by run_async"),
    }
    Ok(())
}
