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
        Commands::Pad {
            session,
            identity,
            action,
        } => {
            let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let name = ctx.resolve_fast_session_name(session.as_deref()).await?;
            let Some(s) = ctx.get_fresh_session(&name, false).await? else {
                eprintln!("[colab] Session '{name}' not found.");
                std::process::exit(1);
            };

            let transport = ctx.build_pad_transport(&s, identity.as_deref()).await?;

            let repl_cmd = match action.unwrap_or(PadAction::Status) {
                PadAction::Status => pad::PadReplCommand::Status,
                PadAction::Use { specs } => pad::PadReplCommand::Use(
                    specs
                        .iter()
                        .map(|sp| pad::ToolchainSpec::parse(sp))
                        .collect::<Result<Vec<_>>>()?,
                ),
                PadAction::Add { packages } => pad::PadReplCommand::Add(
                    packages
                        .iter()
                        .map(|pk| pad::PadPackageSpec::parse(pk))
                        .collect::<Result<Vec<_>>>()?,
                ),
                PadAction::Clone { repo, dir } => pad::PadReplCommand::Clone {
                    spec: pad::PadPackageSpec::parse_gh_clone(&repo, dir.as_deref())?,
                },
                PadAction::Init { template, name } => {
                    let clean_name = match name {
                        Some(n) => {
                            let s = pad::validate_safe_rel_path(&n)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        None => None,
                    };
                    pad::PadReplCommand::Init {
                        template: pad::PadTemplate::parse(&template)?,
                        name: clean_name,
                    }
                }
                PadAction::Run {
                    windows_target,
                    auto_pull,
                    command,
                } => pad::PadReplCommand::Run {
                    command: join_remote_shell_argv(&command),
                    windows_target,
                    auto_pull,
                },
                PadAction::Push { local, remote } => {
                    let clean_rem = match remote {
                        Some(r) => {
                            let s = pad::validate_safe_rel_path(&r)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        None => None,
                    };
                    pad::PadReplCommand::Push {
                        local,
                        remote: clean_rem,
                    }
                }
                PadAction::Pull { remote, local } => {
                    let clean_rem = match remote {
                        Some(r) if r != "." => {
                            let s = pad::validate_safe_rel_path(&r)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        _ => None,
                    };
                    pad::PadReplCommand::Pull {
                        remote: clean_rem,
                        local,
                    }
                }
                PadAction::Ls { subpath } => {
                    let clean_sub = match subpath {
                        Some(r) => {
                            let s = pad::validate_safe_rel_path(&r)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        None => None,
                    };
                    pad::PadReplCommand::Ls { subpath: clean_sub }
                }
                PadAction::Clean => pad::PadReplCommand::Clean,
            };

            pad::execute_pad_repl_command(&repl_cmd, &transport, &workspace_root).await?;
        }

        Commands::Dev {
            session,
            identity,
            json: json_out,
            action,
        } => {
            let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

            match action.unwrap_or(DevAction::Status {
                session: None,
                json: false,
            }) {
                DevAction::Status {
                    session: sub_session,
                    json: sub_json,
                } => {
                    let json_out = json_out || sub_json;
                    let session = session.or(sub_session);
                    let mut local_sessions = ctx.store.list();
                    let mut active_name = session.clone().or_else(|| {
                        if local_sessions.len() == 1 {
                            local_sessions.keys().next().cloned()
                        } else {
                            None
                        }
                    });
                    if let Some(sn) = active_name.clone() {
                        match ctx.get_fresh_session(&sn, true).await {
                            Ok(Some(fresh)) => {
                                local_sessions.insert(sn, fresh);
                            }
                            Ok(None) => {
                                local_sessions = ctx.store.list();
                                if session.is_none() {
                                    active_name = None;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                    let bridge_info = match active_name.as_deref() {
                        Some(sn) => {
                            let rt_creds = local_sessions
                                .get(sn)
                                .map(|s| (s.url.as_str(), s.token.as_str()));
                            pad::probe_bridge_descriptor_with_runtime(&ctx.http, sn, rt_creds).await
                        }
                        None => json!({ "present": false, "healthy": false }),
                    };
                    let settings = ctx.settings_store.load();
                    let (pad_path, pad_exists, pad_files, pad_bytes, pad_bins) =
                        pad::inspect_local_pad_sandbox(&workspace_root);
                    let ssh_ready = which::which("ssh").is_ok()
                        && ssh::resolve_pubkey(identity.as_deref()).is_ok();
                    if json_out {
                        let doc = json!({
                            "version": env!("CARGO_PKG_VERSION"),
                            "workspace_root": workspace_root.to_string_lossy(),
                            "active_session": active_name,
                            "tracked_sessions": local_sessions.keys().collect::<Vec<_>>(),
                            "bridge": bridge_info,
                            "ssh_ready": ssh_ready,
                            "keepalive_enabled": pad::is_runtime_keepalive_enabled(),
                            "dev_mode_saved": settings.chat_dev_mode.unwrap_or(false),
                            "dev_root_saved": settings.chat_dev_root.unwrap_or(false),
                            "local_pad": {
                                "path": pad_path.to_string_lossy(),
                                "exists": pad_exists,
                                "files": pad_files,
                                "bytes": pad_bytes,
                                "windows_binaries": pad_bins,
                            }
                        });
                        println!("{}", serde_json::to_string_pretty(&doc)?);
                    } else {
                        println!(
                            "[dev] colab v{} | workspace: {}",
                            env!("CARGO_PKG_VERSION"),
                            workspace_root.display()
                        );
                        println!(
                            "  session: {} (tracked: {}) | mux bridge healthy: {} | pad kernel: {} | ssh ready: {} | keepalive: {}",
                            active_name.as_deref().unwrap_or("none"),
                            local_sessions.len(),
                            bridge_info["healthy"].as_bool().unwrap_or(false),
                            if bridge_info["pad_kernel_id"].is_string() { "warm" } else { "cold" },
                            ssh_ready,
                            if pad::is_runtime_keepalive_enabled() { "on" } else { "off" }
                        );
                        println!(
                            "  settings: chat_dev_mode={} | chat_dev_root={}",
                            settings.chat_dev_mode.unwrap_or(false),
                            settings.chat_dev_root.unwrap_or(false)
                        );
                        println!(
                            "  local .colab/pad: exists={} | files={} ({} B) | win binaries={}",
                            pad_exists,
                            pad_files,
                            pad_bytes,
                            if pad_bins.is_empty() {
                                "none".to_string()
                            } else {
                                pad_bins.join(", ")
                            }
                        );
                    }
                }
                DevAction::Exec {
                    session: sub_session,
                    json: sub_json,
                    windows_target,
                    auto_pull,
                    workdir,
                    timeout,
                    command,
                } => {
                    let json_out = json_out || sub_json;
                    let session = session.or(sub_session);
                    let t0 = std::time::Instant::now();
                    let name = ctx.resolve_fast_session_name(session.as_deref()).await?;
                    let Some(s) = ctx.get_fresh_session(&name, false).await? else {
                        eprintln!("[colab] Session '{name}' not found.");
                        std::process::exit(1);
                    };
                    let transport = ctx.build_pad_transport(&s, identity.as_deref()).await?;
                    let tx_kind = transport.kind_label();
                    let _ = pad::ensure_ctl_script(&transport).await;
                    let cmd_joined = join_remote_shell_argv(&command);
                    let sh = pad::build_pad_run_shell_cmd(
                        &cmd_joined,
                        workdir.as_deref(),
                        windows_target,
                    )?;
                    let clamped_t = pad::clamp_tool_timeout_secs(
                        Some(timeout),
                        pad::DEFAULT_PAD_EXEC_TIMEOUT_SECS,
                    );
                    let res = transport.exec_bash_captured(&sh, None, clamped_t).await?;
                    let mut pulled_files = 0usize;
                    let mut pulled_bytes = 0u64;
                    if res.code == 0 && auto_pull {
                        let (cnt, bytes, _) = pad::pull_files_from_pad(
                            &transport,
                            &workspace_root,
                            workdir.as_deref(),
                            None,
                        )
                        .await?;
                        pulled_files = cnt;
                        pulled_bytes = bytes;
                    }
                    if json_out {
                        let doc = json!({
                            "session": s.name,
                            "transport": tx_kind,
                            "windows_target": windows_target,
                            "exit_code": res.code,
                            "elapsed_ms": t0.elapsed().as_millis() as u64,
                            "pulled_files": pulled_files,
                            "pulled_bytes": pulled_bytes,
                            "stdout": res.stdout,
                            "stderr": res.stderr,
                        });
                        println!("{}", serde_json::to_string_pretty(&doc)?);
                    } else {
                        if !res.stdout.is_empty() {
                            print!("{}", res.stdout);
                            if !res.stdout.ends_with('\n') {
                                println!();
                            }
                        }
                        if !res.stderr.is_empty() {
                            eprint!("{}", res.stderr);
                            if !res.stderr.ends_with('\n') {
                                eprintln!();
                            }
                        }
                        if auto_pull && res.code == 0 {
                            eprintln!(
                                "[dev] Pulled {pulled_files} file(s) ({pulled_bytes} B) via {tx_kind} in {}ms.",
                                t0.elapsed().as_millis()
                            );
                        }
                    }
                    if res.code != 0 {
                        std::process::exit(res.code);
                    }
                }
                DevAction::Win {
                    session: sub_session,
                    json: sub_json,
                    pull_before,
                    push_after,
                    root_mode,
                    workdir,
                    sync_subpath,
                    timeout,
                    command,
                } => {
                    let json_out = json_out || sub_json;
                    let session = session.or(sub_session);
                    let t0 = std::time::Instant::now();
                    let maybe_tx = if pull_before || push_after {
                        let name = ctx.resolve_fast_session_name(session.as_deref()).await?;
                        let Some(s) = ctx.get_fresh_session(&name, false).await? else {
                            eprintln!("[colab] Session '{name}' not found.");
                            std::process::exit(1);
                        };
                        Some(ctx.build_pad_transport(&s, identity.as_deref()).await?)
                    } else {
                        None
                    };
                    let cmd_joined = join_powershell_argv(&command);
                    let payload = json!({
                        "command": cmd_joined,
                        "workdir": workdir,
                        "root": root_mode,
                        "sync_from_pad": pull_before,
                        "sync_to_pad": push_after,
                        "sync_subpath": sync_subpath,
                        "timeout_secs": timeout,
                    })
                    .to_string();
                    let (report, summary, exit_code) = pad::execute_win_tool_detailed(
                        maybe_tx.as_ref(),
                        &workspace_root,
                        &payload,
                        timeout,
                        root_mode,
                    )
                    .await;
                    let ok = exit_code == Some(0);
                    if json_out {
                        let doc = json!({
                            "ok": ok,
                            "exit_code": exit_code,
                            "root_mode": root_mode,
                            "summary": summary,
                            "elapsed_ms": t0.elapsed().as_millis() as u64,
                            "report": report,
                        });
                        println!("{}", serde_json::to_string_pretty(&doc)?);
                    } else {
                        println!("[dev] {summary}\n{report}");
                    }
                    if !ok {
                        std::process::exit(exit_code.unwrap_or(1));
                    }
                }
            }
        }
        _ => unreachable!("routed by run_async"),
    }
    Ok(())
}
