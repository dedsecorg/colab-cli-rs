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
        Commands::Ls { session, path } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            let data = contents.list_dir(&path).await?;
            ctx.history
                .log_event(&name, "file_operation", json!({ "op": "ls", "path": path }));

            if data["type"].as_str() == Some("directory") {
                if let Some(items) = data["content"].as_array() {
                    let mut entries: Vec<(bool, &str)> = items
                        .iter()
                        .filter_map(|it| {
                            let is_dir = it["type"].as_str() == Some("directory");
                            it["name"].as_str().map(|n| (!is_dir, n))
                        })
                        .collect();
                    entries.sort();
                    for (not_dir, item_name) in entries {
                        let suffix = if !not_dir { "/" } else { "" };
                        println!("{item_name}{suffix}");
                    }
                }
            } else if let Some(n) = data["name"].as_str() {
                println!("{n}");
            }
        }

        Commands::Rm { session, path } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            contents.rm(&path).await?;
            ctx.history
                .log_event(&name, "file_operation", json!({ "op": "rm", "path": path }));
            println!("[colab] Deleted {path}");
        }

        Commands::Upload {
            session,
            local_path,
            remote_path,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            if !local_path.is_file() {
                eprintln!("[colab] Local file '{}' not found.", local_path.display());
                std::process::exit(1);
            }
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            contents.upload(&local_path, &remote_path).await?;
            ctx.history.log_event(
                &name,
                "file_operation",
                json!({ "op": "upload", "local": local_path, "remote": remote_path }),
            );
            println!(
                "[colab] Uploaded '{}' to '{remote_path}'",
                local_path.display()
            );
        }

        Commands::Download {
            session,
            remote_path,
            local_path,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            contents.download(&remote_path, &local_path).await?;
            ctx.history.log_event(
                &name,
                "file_operation",
                json!({ "op": "download", "remote": remote_path, "local": local_path }),
            );
            println!(
                "[colab] Downloaded '{remote_path}' to '{}'",
                local_path.display()
            );
        }

        Commands::Edit {
            session,
            remote_path,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);

            let ext = Path::new(&remote_path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{e}"))
                .unwrap_or_default();

            let tmp = tempfile::Builder::new().suffix(&ext).tempfile()?;
            let tmp_path = tmp.into_temp_path();

            if let Err(err) = contents.download(&remote_path, &tmp_path).await {
                if err
                    .downcast_ref::<HttpStatusError>()
                    .and_then(|err| err.status)
                    != Some(StatusCode::NOT_FOUND)
                {
                    return Err(err);
                }
            }
            let hash_before = Sha256::digest(fs::read(&tmp_path)?);

            let editor_raw = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "notepad.exe".to_string());
            let (editor_prog, editor_args) = split_editor_command(&editor_raw)?;

            let status = Command::new(&editor_prog)
                .args(&editor_args)
                .arg(&tmp_path)
                .status()?;
            anyhow::ensure!(status.success(), "Editor exited with {status}");

            let hash_after = Sha256::digest(fs::read(&tmp_path)?);
            if hash_after != hash_before {
                contents.upload(&tmp_path, &remote_path).await?;
                ctx.history.log_event(
                    &name,
                    "file_operation",
                    json!({ "op": "edit", "remote": remote_path }),
                );
                println!("[colab] Edited and uploaded '{remote_path}'");
            } else {
                println!("[colab] No changes made to '{remote_path}'");
            }
        }

        Commands::Drivemount {
            session,
            path,
            force_remount,
            timeout,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let client = ctx.client_for_account(s.effective_account()).await?;
            let (code, ws_timeout) = build_drivemount_plan(&path, force_remount, timeout);

            println!("[colab] Mounting Google Drive to '{path}' on {name}...");
            ctx.store.update_session(&name, |entry| {
                entry.running = Some("automation(drivemount)".to_string());
            })?;
            let _running_guard = SessionRunningGuard::new(&ctx.store, &name);
            ctx.history.log_event(
                &name,
                "automation",
                json!({
                    "op": "drivemount",
                    "path": path,
                    "force_remount": force_remount,
                    "timeout_secs": timeout,
                    "outer_ws_timeout_secs": ws_timeout,
                    "code": code,
                }),
            );

            let mut rt = ColabRuntime::new(
                ctx.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );
            let mut hook = |out: &Value| render_output_item(out, None, false);
            let result = rt
                .execute_code(
                    &code,
                    true,
                    Some(ws_timeout),
                    Some(&mut hook),
                    Some((&client, &s.endpoint)),
                )
                .await;

            let new_kid = rt.kernel_id;
            let new_sid = Some(rt.session_id);
            ctx.store.update_session(&name, |entry| {
                entry.running = None;
                entry.kernel_id = new_kid;
                entry.session_id = new_sid;
            })?;
            let outputs = result?;
            ctx.history.log_event(
                &name,
                "automation_result",
                json!({ "op": "drivemount", "outputs": outputs }),
            );
            exit_on_kernel_error(&outputs);
        }

        Commands::Auth {
            session,
            json: top_json,
            action,
        } => {
            if action.is_none() && session.is_some() {
                ctx.run_vm_auth(session.as_deref()).await?;
                return Ok(());
            }

            match action.unwrap_or(AuthAction::Status { json: false }) {
                AuthAction::Status { json: sub_json } => {
                    ctx.print_whoami_or_status(top_json || sub_json).await?;
                }
                AuthAction::Vm {
                    session: sub_session,
                } => {
                    let target_s = sub_session.or(session);
                    ctx.run_vm_auth(target_s.as_deref()).await?;
                }
                AuthAction::Login {
                    alias,
                    prefer,
                    no_browser,
                } => {
                    if ctx.auth_provider == AuthProvider::Adc {
                        anyhow::bail!(
                            "`colab auth login` manages OAuth2 accounts. For ADC, run `gcloud auth application-default login`."
                        );
                    }
                    if no_browser {
                        std::env::set_var("COLAB_NO_BROWSER", "1");
                    }
                    let (chosen_alias, info) = login_oauth_account(
                        &ctx.http,
                        ctx.oauth_cfg_path.as_deref(),
                        alias.as_deref(),
                        prefer,
                        &ctx.settings_store,
                    )
                    .await?;
                    println!(
                        "[colab] Signed in as '{}' ({}){}.",
                        chosen_alias,
                        info.email.as_deref().unwrap_or("OAuth2 token stored"),
                        if prefer {
                            " [pinned as preferred_user]"
                        } else {
                            " [set as last_user]"
                        }
                    );
                }
                AuthAction::List { json: sub_json } => {
                    let want_json = top_json || sub_json;
                    let settings = ctx.settings_store.load();
                    let tracked = ctx.store.list();
                    let mut aliases: BTreeSet<String> = settings.accounts.keys().cloned().collect();
                    if aliases.is_empty()
                        || has_keyring_token_for_account(DEFAULT_USER_ID)
                        || tracked
                            .values()
                            .any(|s| s.effective_account() == DEFAULT_USER_ID)
                    {
                        aliases.insert(DEFAULT_USER_ID.to_string());
                    }

                    let mut rows = Vec::new();
                    for alias in aliases {
                        let meta = settings.accounts.get(&alias);
                        let has_tok = has_keyring_token_for_account(&alias);
                        let active_vms = tracked
                            .values()
                            .filter(|s| s.effective_account().eq_ignore_ascii_case(&alias))
                            .count();
                        let is_active = ctx.active_account.alias == alias;
                        let is_pref = settings.preferred_user.as_deref() == Some(alias.as_str());
                        let is_last = settings.last_user.as_deref() == Some(alias.as_str());
                        rows.push(json!({
                            "alias": alias,
                            "email": meta.and_then(|m| m.email.clone()),
                            "active": is_active,
                            "preferred": is_pref,
                            "last_used": is_last,
                            "keyring_token": has_tok,
                            "quota_project": meta.and_then(|m| m.quota_project.clone()),
                            "secret_count": meta.map(|m| m.secret_keys.len()).unwrap_or(0),
                            "tracked_sessions": active_vms,
                        }));
                    }

                    if want_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "active_account": ctx.active_account.alias,
                                "resolution_source": ctx.active_account.source.as_str(),
                                "preferred_user": settings.preferred_user,
                                "last_user": settings.last_user,
                                "accounts": rows,
                            }))?
                        );
                    } else {
                        println!(
                            "[colab] Configured Accounts (active: '{}' via {}):",
                            ctx.active_account.alias,
                            ctx.active_account.source.as_str()
                        );
                        for r in &rows {
                            let mark = if r["active"].as_bool() == Some(true) {
                                "*"
                            } else {
                                " "
                            };
                            let alias = r["alias"].as_str().unwrap_or("");
                            let email = r["email"].as_str().unwrap_or("<not recorded>");
                            let mut tags = Vec::new();
                            if r["preferred"].as_bool() == Some(true) {
                                tags.push("preferred");
                            }
                            if r["last_used"].as_bool() == Some(true) {
                                tags.push("last");
                            }
                            if r["keyring_token"].as_bool() == Some(true) {
                                tags.push("logged-in");
                            } else {
                                tags.push("logged-out");
                            }
                            let vms = r["tracked_sessions"].as_u64().unwrap_or(0);
                            println!(
                                " {mark} {alias:14} | {email:30} | VMs: {vms} | [{}]",
                                tags.join(", ")
                            );
                        }
                    }
                }
                AuthAction::Switch { account, prefer } => {
                    let settings = ctx.settings_store.load();
                    let resolved = resolve_account_identifier(&settings, &account)?;
                    if !settings.accounts.contains_key(&resolved)
                        && !has_keyring_token_for_account(&resolved)
                    {
                        anyhow::bail!(
                            "Account '{resolved}' is not logged in yet. Run `colab auth login --alias {resolved}` first."
                        );
                    }
                    let res_copy = resolved.clone();
                    ctx.settings_store.update(|st| {
                        st.last_user = Some(res_copy.clone());
                        if prefer {
                            st.preferred_user = Some(res_copy);
                        }
                        Ok(())
                    })?;
                    if !prefer
                        && settings
                            .preferred_user
                            .as_deref()
                            .is_some_and(|p| p != resolved)
                    {
                        println!(
                            "[colab] Updated last_user -> '{resolved}' (note: preferred_user '{}' still takes priority; pass `--prefer` or `colab auth prefer --clear` to override).",
                            settings.preferred_user.as_deref().unwrap_or("")
                        );
                    } else {
                        println!(
                            "[colab] Switched active account -> '{resolved}'{}.",
                            if prefer {
                                " (pinned as preferred_user)"
                            } else {
                                ""
                            }
                        );
                    }
                }
                AuthAction::Prefer { account, clear } => {
                    if clear {
                        ctx.settings_store.update(|st| {
                            st.preferred_user = None;
                            Ok(())
                        })?;
                        println!(
                            "[colab] Cleared preferred_user (will follow last_user / default)."
                        );
                    } else if let Some(q) = account {
                        let settings = ctx.settings_store.load();
                        let resolved = resolve_account_identifier(&settings, &q)?;
                        let res_copy = resolved.clone();
                        ctx.settings_store.update(|st| {
                            st.preferred_user = Some(res_copy.clone());
                            st.last_user = Some(res_copy);
                            Ok(())
                        })?;
                        println!("[colab] Pinned preferred_user -> '{resolved}'.");
                    } else {
                        let settings = ctx.settings_store.load();
                        println!(
                            "[colab] preferred_user: {} | last_user: {} | effective: '{}' (via {})",
                            settings.preferred_user.as_deref().unwrap_or("<unset>"),
                            settings.last_user.as_deref().unwrap_or("<unset>"),
                            ctx.active_account.alias,
                            ctx.active_account.source.as_str()
                        );
                    }
                }
                AuthAction::Logout { account, all } => {
                    ctx.execute_logout(account.as_deref(), all).await?;
                }
                AuthAction::Token => {
                    let tok = get_access_token_for_account(
                        &ctx.http,
                        ctx.oauth_cfg_path.as_deref(),
                        ctx.auth_provider,
                        &ctx.active_account.alias,
                        false,
                        Some(&ctx.settings_store),
                    )
                    .await?;
                    println!("{tok}");
                }
                AuthAction::Secret { action } => {
                    ctx.execute_secret_action(action, top_json)?;
                }
            }
        }

        Commands::Log {
            session,
            lines,
            event_type,
            output,
        } => {
            if let Some(path) = &output {
                history_export_extension(path)?;
            }
            if session.is_none() && output.is_none() {
                let list = ctx.history.list_sessions();
                if list.is_empty() {
                    println!("[colab] No session history found.");
                } else {
                    println!("[colab] Sessions with history logs:");
                    for n in list {
                        println!("  {n}");
                    }
                }
                return Ok(());
            }

            let mut events = if let Some(name) = &session {
                state::validate_session_name(name)?;
                anyhow::ensure!(
                    ctx.history.has_history(name)? || ctx.store.get(name).is_some(),
                    "No session or recorded history found for '{name}'."
                );
                ctx.history.read_history(name)?
            } else {
                let mut events = Vec::new();
                for name in ctx.history.list_sessions_checked()? {
                    events.extend(ctx.history.read_history(&name)?);
                }
                events.sort_by(|left, right| {
                    let timestamp = |event: &Value| {
                        event["timestamp"]
                            .as_str()
                            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                    };
                    timestamp(left).cmp(&timestamp(right))
                });
                events
            };
            if let Some(et) = event_type {
                events.retain(|e| e["event_type"].as_str() == Some(et.as_str()));
            }
            if let Some(n) = lines {
                if events.len() > n {
                    events = events.split_off(events.len() - n);
                }
            }

            if let Some(out_path) = output {
                export_history(
                    &events,
                    session.as_deref().unwrap_or("All sessions"),
                    &out_path,
                )?;
            } else if events.is_empty() {
                println!("[colab] No matching history entries.");
            } else {
                for ev in events {
                    let ts = ev["timestamp"]
                        .as_str()
                        .unwrap_or("")
                        .split('.')
                        .next()
                        .unwrap_or("")
                        .replace('T', " ");
                    let et = ev["event_type"].as_str().unwrap_or("unknown");
                    match et {
                        "execution" => {
                            let preview: String = ev["code"]
                                .as_str()
                                .unwrap_or("")
                                .trim()
                                .lines()
                                .next()
                                .unwrap_or("")
                                .chars()
                                .take(60)
                                .collect();
                            println!("[{ts}] EXEC: {preview}...");
                        }
                        "file_operation" => {
                            let p = ev["path"]
                                .as_str()
                                .or_else(|| ev["remote"].as_str())
                                .unwrap_or("");
                            println!("[{ts}] FILE: {} {p}", ev["op"].as_str().unwrap_or(""));
                        }
                        "automation" => {
                            println!("[{ts}] AUTO: {}", ev["op"].as_str().unwrap_or(""));
                        }
                        _ => println!("[{ts}] EVENT: {et}"),
                    }
                }
            }
        }
        _ => unreachable!("routed by run_async"),
    }
    Ok(())
}
