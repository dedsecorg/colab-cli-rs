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
        Commands::Update {
            check,
            force,
            target,
            winget,
            json: top_json,
            action,
        } => {
            update::cleanup_stale_old_binaries(&ctx.settings_store);

            if winget && (check || force || target.is_some() || action.is_some()) {
                anyhow::bail!(
                    "--winget cannot be combined with --check, --force, --target, or update subcommands."
                );
            }
            if action.is_some() && (check || force) {
                anyhow::bail!(
                    "--check and --force cannot be combined with 'colab update <status|auto|check>' subcommands."
                );
            }
            if target.is_some()
                && matches!(
                    action,
                    Some(
                        UpdateAction::Status { .. }
                            | UpdateAction::Auto { .. }
                            | UpdateAction::Check { mode: Some(_), .. }
                    )
                )
            {
                anyhow::bail!(
                    "--target can only be used with 'colab update' or 'colab update check'."
                );
            }

            if winget {
                let code = update::run_winget_upgrade()?;
                if top_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "method": "winget",
                            "package_id": update::WINGET_PACKAGE_ID,
                            "exit_code": code,
                            "ok": code == 0,
                        }))?
                    );
                }
                if code != 0 {
                    if !top_json {
                        eprintln!(
                            "[colab] Tip: Run 'colab update' (without --winget) to install the latest SHA-256 verified release directly from GitHub Releases without waiting for WinGet catalog sync."
                        );
                    }
                    std::process::exit(code);
                }
                return Ok(());
            }

            match action {
                Some(UpdateAction::Status { json: sub_json }) => {
                    let snap = update::snapshot_status(&ctx.settings_store);
                    if top_json || sub_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&update::serialize_status_json(&snap))?
                        );
                    } else {
                        println!("{}", update::format_status_human(&snap));
                    }
                    return Ok(());
                }
                Some(UpdateAction::Auto {
                    mode,
                    json: sub_json,
                }) => {
                    let want_json = top_json || sub_json;
                    if let Some(m) = mode {
                        let (_, enabled) =
                            update::set_auto_update(&ctx.settings_store, m.as_option_bool())?;
                        if !want_json {
                            println!(
                                "[colab] Persistent automatic updates -> '{}' (saved to {}).",
                                if enabled { "on" } else { "off" },
                                ctx.settings_store.path().display()
                            );
                        }
                    }
                    let snap = update::snapshot_status(&ctx.settings_store);
                    if want_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&update::serialize_status_json(&snap))?
                        );
                    } else if mode.is_none() {
                        println!("{}", update::format_status_human(&snap));
                    }
                    return Ok(());
                }
                Some(UpdateAction::Check {
                    mode: Some(m),
                    json: sub_json,
                }) => {
                    let want_json = top_json || sub_json;
                    let (_, enabled) =
                        update::set_update_check(&ctx.settings_store, m.as_option_bool())?;
                    if want_json {
                        let snap = update::snapshot_status(&ctx.settings_store);
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&update::serialize_status_json(&snap))?
                        );
                    } else {
                        println!(
                            "[colab] Periodic background update checks -> '{}' (saved to {}).",
                            if enabled { "on" } else { "off" },
                            ctx.settings_store.path().display()
                        );
                    }
                    return Ok(());
                }
                Some(UpdateAction::Check {
                    mode: None,
                    json: sub_json,
                }) => {
                    let want_json = top_json || sub_json;
                    let outcome = update::perform_update(
                        &ctx.http,
                        &ctx.settings_store,
                        &update::UpdateOptions {
                            check_only: true,
                            force: false,
                            target_tag: target,
                            ..Default::default()
                        },
                    )
                    .await?;
                    if want_json {
                        println!("{}", serde_json::to_string_pretty(&outcome)?);
                    } else {
                        println!("{}", update::format_outcome_human(&outcome));
                    }
                    return Ok(());
                }
                None => {}
            }

            let outcome = update::perform_update(
                &ctx.http,
                &ctx.settings_store,
                &update::UpdateOptions {
                    check_only: check,
                    force,
                    target_tag: target,
                    ..Default::default()
                },
            )
            .await?;
            if top_json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!("{}", update::format_outcome_human(&outcome));
            }
        }

        Commands::Logout { account, all } => {
            ctx.execute_logout(account.as_deref(), all).await?;
        }

        Commands::Whoami { json } => {
            ctx.print_whoami_or_status(json).await?;
        }

        Commands::Secret { json, action } => {
            ctx.execute_secret_action(action, json)?;
        }

        Commands::TestPublicApi { json } => {
            let client = ctx.client().await?;
            let (pub_ok, tun_ok) = client
                .check_api_access_for_account(&ctx.settings_store, Some(&ctx.active_account.alias))
                .await;
            if json {
                let doc = json!({
                    "account": ctx.active_account.alias,
                    "auth_provider": ctx.auth_provider.as_str(),
                    "public_api": {
                        "host": "colaboratory.googleapis.com",
                        "ok": pub_ok,
                    },
                    "tunnel_api": {
                        "host": "colab.research.google.com",
                        "ok": tun_ok,
                    },
                });
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                println!(
                    "Public API (colaboratory.googleapis.com): {}",
                    if pub_ok { "OK" } else { "FAILED" }
                );
                println!(
                    "Tunnel API (colab.research.google.com):   {}",
                    if tun_ok { "OK" } else { "FAILED" }
                );
            }
        }

        Commands::InitGcpProjectForPublicApi {
            project,
            global,
            enable_api,
            dry_run,
        } => {
            let acc = ctx.active_account.alias.clone();
            let resolved_proj = match project
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    std::env::var("COLAB_QUOTA_PROJECT")
                        .ok()
                        .or_else(|| std::env::var("GOOGLE_CLOUD_QUOTA_PROJECT").ok())
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                }) {
                Some(p) => p,
                None => {
                    if let Some(gcloud_proj) = try_read_gcloud_default_project() {
                        gcloud_proj
                    } else {
                        discover_gcp_project_via_rest(ctx, &acc).await?
                    }
                }
            };
            anyhow::ensure!(
                is_valid_gcp_project_id(&resolved_proj),
                "Invalid GCP project ID '{resolved_proj}'"
            );

            if dry_run {
                println!(
                    "[colab] Dry run: would configure quota_project='{resolved_proj}' ({}) and enable use_public_api.",
                    if global {
                        "global".to_string()
                    } else {
                        format!("account '{acc}'")
                    }
                );
                println!(
                    "[colab] GCP API enablement command: gcloud services enable colaboratory.googleapis.com --project {resolved_proj}"
                );
                return Ok(());
            }

            if enable_api {
                enable_colaboratory_api_on_project(ctx, &acc, &resolved_proj).await?;
            }

            ctx.settings_store.update(|st| {
                st.use_public_api = true;
                if global {
                    st.quota_project = Some(resolved_proj.clone());
                } else {
                    st.accounts.entry(acc.clone()).or_default().quota_project =
                        Some(resolved_proj.clone());
                }
                Ok(())
            })?;

            println!(
                "[colab] Saved quota project '{resolved_proj}' ({}) and enabled Public API mode.",
                if global {
                    "global".to_string()
                } else {
                    format!("account '{acc}'")
                }
            );
            if !enable_api {
                println!(
                    "  Tip: ensure the API is enabled with: gcloud services enable colaboratory.googleapis.com --project {resolved_proj}"
                );
            }
            if let Ok(client) = ctx.client().await {
                let (pub_ok, _) = client
                    .check_api_access_for_account(&ctx.settings_store, Some(&acc))
                    .await;
                println!(
                    "  Public API probe (colaboratory.googleapis.com): {}",
                    if pub_ok {
                        "OK"
                    } else {
                        "FAILED (verify `colaboratory.googleapis.com` is enabled and IAM role `serviceusage.services.use` is granted)"
                    }
                );
            }
        }

        Commands::Specs { json: want_json } => {
            let report = match ctx.client().await {
                Ok(client) => client.get_runtime_specs(Some(&ctx.settings_store)).await,
                Err(_) => client::RuntimeSpecsReport {
                    source: "builtin_catalog".to_string(),
                    specs: client::builtin_runtime_specs(),
                },
            };
            if want_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "[colab] Available Runtime Specifications (source: {}):",
                    report.source
                );
                for sp in &report.specs {
                    println!(
                        "  {:7} | {:16} | Shapes: {}",
                        sp.variant,
                        hardware_label(&sp.accelerator),
                        sp.shapes.join(", ")
                    );
                }
            }
        }

        Commands::Usage { json: want_json } => {
            let client = ctx.client().await?;
            let report = client.get_usage_report(Some(&ctx.settings_store)).await?;
            if want_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", format_usage_report(&report));
            }
        }
        _ => unreachable!("routed by run_async"),
    }
    Ok(())
}

const CRM_API_BASE: &str = concat!("https", "://", "cloudresourcemanager", ".googleapis.com");
const SERVICE_USAGE_API_BASE: &str = concat!("https", "://", "serviceusage", ".googleapis.com");

pub(crate) fn is_valid_gcp_project_id(proj: &str) -> bool {
    !proj.is_empty()
        && proj.len() <= 64
        && proj
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '.'))
}

fn try_read_gcloud_default_project() -> Option<String> {
    let out = Command::new("gcloud")
        .args(["config", "get-value", "project", "--quiet"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() || stdout == "(unset)" {
        None
    } else {
        Some(stdout)
    }
}

fn extract_google_api_error_detail(body: &str) -> String {
    if let Ok(doc) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = doc
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let clipped: String = msg.chars().take(240).collect();
            return format!(": {clipped}");
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        let clipped: String = trimmed.chars().take(180).collect();
        format!(": {clipped}")
    }
}

pub(crate) fn parse_active_gcp_projects_from_crm(doc: &Value) -> Vec<String> {
    let mut all_active = BTreeSet::new();
    if let Some(items) = doc.get("projects").and_then(Value::as_array) {
        for item in items {
            let state_ok = item
                .get("lifecycleState")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("ACTIVE"))
                .unwrap_or(true);
            if !state_ok {
                continue;
            }
            if let Some(pid) = item
                .get("projectId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_valid_gcp_project_id(s))
            {
                all_active.insert(pid.to_string());
            }
        }
    }
    let non_sys: Vec<String> = all_active
        .iter()
        .filter(|p| !p.starts_with("sys-"))
        .cloned()
        .collect();
    if non_sys.is_empty() {
        all_active.into_iter().collect()
    } else {
        non_sys
    }
}

pub(crate) fn select_single_gcp_project_id(projects: &[String], account: &str) -> Result<String> {
    match projects {
        [] => anyhow::bail!(
            "No active GCP project found for account '{account}' via Cloud Resource Manager (and `gcloud` has no default project); pass `--project <GCP_PROJECT_ID>` explicitly."
        ),
        [only] => Ok(only.clone()),
        many => {
            let preview: Vec<&str> = many.iter().take(8).map(String::as_str).collect();
            let suffix = if many.len() > 8 { ", ..." } else { "" };
            anyhow::bail!(
                "Multiple active GCP projects found for account '{account}' ({}{suffix}); pass `--project <GCP_PROJECT_ID>` explicitly.",
                preview.join(", ")
            )
        }
    }
}

pub(crate) fn parse_service_usage_operation_done(doc: &Value) -> Result<bool> {
    if let Some(err) = doc.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        anyhow::bail!("Service Usage operation failed: {msg}");
    }
    Ok(doc.get("done").and_then(Value::as_bool).unwrap_or(false))
}

async fn discover_gcp_project_via_rest(ctx: &AppContext, account: &str) -> Result<String> {
    let token = get_access_token_for_account(
        &ctx.http,
        ctx.oauth_cfg_path.as_deref(),
        ctx.auth_provider,
        account,
        false,
        Some(&ctx.settings_store),
    )
    .await
    .context(
        "Pass `--project <GCP_PROJECT_ID>` (failed to obtain access token for Cloud Resource Manager project discovery)",
    )?;

    let list_url = format!("{CRM_API_BASE}/v1/projects?filter=lifecycleState%3AACTIVE&pageSize=50");
    let resp = ctx
        .http
        .get(&list_url)
        .bearer_auth(&token)
        .send()
        .await
        .context(
            "Pass `--project <GCP_PROJECT_ID>` (Cloud Resource Manager project discovery request failed)",
        )?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = extract_google_api_error_detail(&body);
        anyhow::bail!(
            "Pass `--project <GCP_PROJECT_ID>` explicitly (`gcloud` default project unavailable and Cloud Resource Manager returned HTTP {}{detail}).",
            status.as_u16()
        );
    }
    let doc: Value = serde_json::from_str(&body)
        .context("Failed to parse Cloud Resource Manager projects response")?;
    let projects = parse_active_gcp_projects_from_crm(&doc);
    let chosen = select_single_gcp_project_id(&projects, account)?;
    println!("[colab] Discovered active GCP project '{chosen}' via Cloud Resource Manager API.");
    Ok(chosen)
}

async fn enable_colaboratory_api_on_project(
    ctx: &AppContext,
    account: &str,
    resolved_proj: &str,
) -> Result<()> {
    match Command::new("gcloud")
        .args([
            "services",
            "enable",
            "colaboratory.googleapis.com",
            "--project",
            resolved_proj,
        ])
        .status()
    {
        Ok(status) => {
            println!(
                "[colab] Enabled colaboratory.googleapis.com on project '{resolved_proj}' via gcloud."
            );
            anyhow::ensure!(
                status.success(),
                "`gcloud services enable colaboratory.googleapis.com` exited with {status}"
            );
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            println!(
                "[colab] `gcloud` not on PATH; enabling colaboratory.googleapis.com on project '{resolved_proj}' via Service Usage REST API..."
            );
        }
        Err(e) => {
            return Err(e).context("Failed executing `gcloud services enable`");
        }
    }

    let token = get_access_token_for_account(
        &ctx.http,
        ctx.oauth_cfg_path.as_deref(),
        ctx.auth_provider,
        account,
        false,
        Some(&ctx.settings_store),
    )
    .await?;

    let enable_url = format!(
        "{SERVICE_USAGE_API_BASE}/v1/projects/{resolved_proj}/services/colaboratory.googleapis.com:enable"
    );
    let resp = ctx
        .http
        .post(&enable_url)
        .bearer_auth(&token)
        .header("X-Goog-User-Project", resolved_proj)
        .json(&json!({}))
        .send()
        .await
        .context("Service Usage enable request failed")?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = extract_google_api_error_detail(&body);
        anyhow::bail!(
            "Service Usage API returned HTTP {} while enabling colaboratory.googleapis.com on '{resolved_proj}'{detail}",
            status.as_u16()
        );
    }
    let op_doc: Value =
        serde_json::from_str(&body).context("Failed parsing Service Usage operation JSON")?;
    if parse_service_usage_operation_done(&op_doc)? {
        return Ok(());
    }
    let op_name = op_doc
        .get("name")
        .and_then(Value::as_str)
        .map(|s| s.trim_start_matches('/'))
        .filter(|s| s.starts_with("operations/"))
        .ok_or_else(|| {
            anyhow::anyhow!("Service Usage returned an incomplete operation without a valid name")
        })?;
    let poll_url = format!("{SERVICE_USAGE_API_BASE}/v1/{op_name}");
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let poll_resp = ctx
            .http
            .get(&poll_url)
            .bearer_auth(&token)
            .header("X-Goog-User-Project", resolved_proj)
            .send()
            .await
            .context("Failed polling Service Usage operation")?;
        let poll_status = poll_resp.status();
        let poll_body = poll_resp.text().await.unwrap_or_default();
        if !poll_status.is_success() {
            let detail = extract_google_api_error_detail(&poll_body);
            anyhow::bail!(
                "Service Usage operation poll returned HTTP {}{detail}",
                poll_status.as_u16()
            );
        }
        let poll_doc: Value = serde_json::from_str(&poll_body)
            .context("Failed parsing Service Usage operation poll JSON")?;
        if parse_service_usage_operation_done(&poll_doc)? {
            return Ok(());
        }
    }
    anyhow::bail!(
        "Timed out waiting for Service Usage operation '{op_name}' to complete on project '{resolved_proj}'"
    )
}
