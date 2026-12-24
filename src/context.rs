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
use crate::helpers::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnauthorizedRecoveryPlan {
    RetryWithRotatedCreds,
    KeepSessionUnpruned,
    PruneDeadAssignment,
}

pub(crate) fn plan_unauthorized_recovery(
    old_url: &str,
    old_token: &str,
    refreshed: Option<(&str, &str)>,
) -> UnauthorizedRecoveryPlan {
    match refreshed {
        Some((new_url, new_tok)) if new_tok != old_token || new_url != old_url => {
            UnauthorizedRecoveryPlan::RetryWithRotatedCreds
        }
        Some(_) => UnauthorizedRecoveryPlan::KeepSessionUnpruned,
        None => UnauthorizedRecoveryPlan::PruneDeadAssignment,
    }
}

pub(crate) struct AppContext {
    pub(crate) http: Client,
    pub(crate) store: StateStore,
    pub(crate) settings_store: SettingsStore,
    pub(crate) history: HistoryLogger,
    pub(crate) oauth_cfg_path: Option<String>,
    pub(crate) config_override: Option<PathBuf>,
    pub(crate) auth_provider: AuthProvider,
    pub(crate) use_public_api_flag: Option<bool>,
    pub(crate) active_account: ResolvedAccount,
}

impl AppContext {
    pub(crate) fn new(cli: &Cli, use_public_api_flag: Option<bool>) -> Result<Self> {
        let mut http_builder = Client::builder().user_agent("colab-cli");
        if let Some(raw_proxy) = cli
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            http_builder = http_builder.proxy(
                reqwest::Proxy::all(raw_proxy)
                    .with_context(|| format!("Invalid proxy URL '{raw_proxy}'"))?,
            );
        }
        let settings_store = SettingsStore::new()?;
        let active_account = resolve_active_account(&settings_store.load(), cli.user.as_deref())?;
        Ok(Self {
            http: http_builder.build()?,
            store: StateStore::new(cli.config.as_deref())?,
            settings_store,
            history: HistoryLogger::new()?,
            oauth_cfg_path: cli.client_oauth_config.clone(),
            config_override: cli.config.clone(),
            auth_provider: cli.auth,
            use_public_api_flag,
            active_account,
        })
    }

    pub(crate) fn proxy_forward_flags_for_session(
        &self,
        s: Option<&SessionState>,
    ) -> ssh::ProxyForwardFlags {
        let multi_configured = self.settings_store.load().accounts.len() > 1;
        let user = match s {
            Some(st) => {
                let owner = st.effective_account();
                (multi_configured || owner != DEFAULT_USER_ID).then(|| owner.to_string())
            }
            None => (multi_configured || self.active_account.alias != DEFAULT_USER_ID)
                .then(|| self.active_account.alias.clone()),
        };
        ssh::ProxyForwardFlags {
            oauth_config_path: self.oauth_cfg_path.clone(),
            use_public_api: self.use_public_api_flag,
            user,
        }
    }

    pub(crate) async fn client(&self) -> Result<ColabClient> {
        self.client_for_account(&self.active_account.alias).await
    }

    pub(crate) async fn client_for_account(&self, account: &str) -> Result<ColabClient> {
        let token = get_access_token_for_account(
            &self.http,
            self.oauth_cfg_path.as_deref(),
            self.auth_provider,
            account,
            false,
            Some(&self.settings_store),
        )
        .await?;
        let settings = self.settings_store.load();
        let use_pub = self.use_public_api_flag.unwrap_or(settings.use_public_api);
        Ok(ColabClient::new(
            self.http.clone(),
            token,
            use_pub,
            quota_project_for_account(self.auth_provider, Some(&settings), Some(account)),
        ))
    }

    pub(crate) fn prune_session(&self, name: &str) {
        let _ = self.store.remove(name);
        pad::clear_local_pad_bridge_info(name);
        self.history
            .log_event(name, "session_terminated", json!({ "reason": "pruned" }));
    }

    pub(crate) async fn sync_sessions(
        &self,
    ) -> Result<(HashMap<String, SessionState>, Vec<client::ListedAssignment>)> {
        let target_acc = self.active_account.alias.as_str();
        let initial_local = self.store.list();
        let client = self.client().await?;
        let assignments = client.list_assignments(Some(&self.settings_store)).await?;

        let has_any_for_account = |map: &HashMap<String, SessionState>| {
            map.values()
                .any(|s| s.effective_account().eq_ignore_ascii_case(target_acc))
        };
        if !has_any_for_account(&initial_local) && !has_any_for_account(&self.store.list()) {
            return Ok((HashMap::new(), assignments));
        }

        let remote_by_ep: HashMap<&str, (String, String, chrono::DateTime<Utc>)> = assignments
            .iter()
            .map(|a| {
                (
                    a.endpoint.as_str(),
                    (
                        a.runtime_proxy_info.token.clone(),
                        a.runtime_proxy_info.url.clone(),
                        a.runtime_proxy_info.expires_at(),
                    ),
                )
            })
            .collect();

        let (all_local, pruned_names) = self
            .store
            .reconcile_assignments_for_account(target_acc, &remote_by_ep)?;
        for name in &pruned_names {
            pad::clear_local_pad_bridge_info(name);
            self.history
                .log_event(name, "session_terminated", json!({ "reason": "pruned" }));
        }

        if !pruned_names.is_empty() {
            eprintln!(
                "[colab] Pruned {} stale local session(s).",
                pruned_names.len()
            );
        }
        let account_local = all_local
            .into_iter()
            .filter(|(_, s)| s.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        Ok((account_local, assignments))
    }

    pub(crate) async fn resolve_session_name(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(s) = explicit {
            state::validate_session_name(s)?;
            return Ok(s.to_string());
        }
        let target_acc = self.active_account.alias.as_str();
        let local: HashMap<String, SessionState> = self
            .store
            .list()
            .into_iter()
            .filter(|(_, st)| st.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        if local.is_empty() {
            eprintln!("[colab] Error: No active sessions found. Create one with 'colab new'.");
            std::process::exit(1);
        }
        let (synced, _) = self.sync_sessions().await?;
        let mut names: Vec<String> = synced.keys().cloned().collect();
        names.sort();
        match names.len() {
            0 => {
                eprintln!("[colab] Error: No active sessions found. Create one with 'colab new'.");
                std::process::exit(1);
            }
            1 => {
                eprintln!("[colab] Using unique session '{}'.", names[0]);
                Ok(names.remove(0))
            }
            _ => {
                eprintln!(
                    "[colab] Error: Multiple active sessions found. Specify one with -s: {}",
                    names.join(", ")
                );
                std::process::exit(1);
            }
        }
    }

    pub(crate) async fn resolve_fast_session_name(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(s) = explicit {
            state::validate_session_name(s)?;
            return Ok(s.to_string());
        }
        let target_acc = self.active_account.alias.as_str();
        let local: HashMap<String, SessionState> = self
            .store
            .list()
            .into_iter()
            .filter(|(_, st)| st.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        if local.len() == 1 {
            if let Some((name, st)) = local.into_iter().next() {
                let fresh = st
                    .token_expires_at
                    .map(|exp| exp - Utc::now() > Duration::minutes(5))
                    .unwrap_or(false);
                if fresh {
                    return Ok(name);
                }
            }
        }
        self.resolve_session_name(None).await
    }

    pub(crate) async fn build_pad_transport(
        &self,
        s: &SessionState,
        identity: Option<&str>,
    ) -> Result<pad::PadTransport> {
        let pref = pad::PadTransportPreference::from_env();
        match pref {
            pad::PadTransportPreference::Kernel => Ok(pad::PadTransport::Kernel {
                session_name: s.name.clone(),
                params: pad::PadKernelParams::for_scratchpad(
                    self.http.clone(),
                    &s.name,
                    &s.url,
                    &s.token,
                ),
            }),
            pad::PadTransportPreference::Ssh => {
                which::which("ssh").context(
                    "COLAB_PAD_TRANSPORT=ssh requested, but OpenSSH ('ssh') was not found on PATH",
                )?;
                let _ = ssh::resolve_pubkey(identity).map_err(|code| {
                    anyhow::anyhow!(
                        "COLAB_PAD_TRANSPORT=ssh requested, but SSH public key resolution failed (exit {code})"
                    )
                })?;
                let proxy_cmd = ssh::build_proxy_command_line_ext(
                    &s.name,
                    identity,
                    "cmd",
                    self.auth_provider,
                    self.config_override.as_deref(),
                    &self.proxy_forward_flags_for_session(Some(s)),
                )?;
                Ok(pad::PadTransport::Ssh {
                    session_name: s.name.clone(),
                    proxy_cmd,
                    identity: identity.map(str::to_string),
                })
            }
            pad::PadTransportPreference::Bridge => {
                pad::try_connect_existing_bridge(&self.http, &s.name)
                    .await
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "COLAB_PAD_TRANSPORT=bridge requested, but no healthy loopback mux bridge is active for session '{}'",
                            s.name
                        )
                    })
            }
            pad::PadTransportPreference::Auto => {
                if let Some(bridge) = pad::try_connect_existing_bridge(&self.http, &s.name).await {
                    Ok(bridge)
                } else {
                    Ok(pad::PadTransport::Kernel {
                        session_name: s.name.clone(),
                        params: pad::PadKernelParams::for_scratchpad(
                            self.http.clone(),
                            &s.name,
                            &s.url,
                            &s.token,
                        ),
                    })
                }
            }
        }
    }

    pub(crate) async fn list_fresh_sessions(&self) -> Vec<SessionState> {
        let target_acc = self.active_account.alias.as_str();
        let local: HashMap<String, SessionState> = self
            .store
            .list()
            .into_iter()
            .filter(|(_, s)| s.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        if local.is_empty() {
            return Vec::new();
        }
        let any_stale = local.values().any(|s| match s.token_expires_at {
            Some(exp) => exp - Utc::now() <= Duration::minutes(5),
            None => true,
        });
        let map = if any_stale {
            match self.sync_sessions().await {
                Ok((synced, _)) => synced,
                Err(_) => local,
            }
        } else {
            local
        };
        let mut active: Vec<SessionState> = map.into_values().collect();
        active.sort_by(|a, b| a.name.cmp(&b.name));
        active
    }

    pub(crate) fn sync_runtime_kernel_state(&self, name: &str, rt: &ColabRuntime) -> Result<()> {
        let new_kid = rt.kernel_id.clone();
        let new_sid = Some(rt.session_id.clone());
        self.store.update_session(name, |entry| {
            entry.kernel_id = new_kid;
            entry.session_id = new_sid;
        })?;
        Ok(())
    }

    pub(crate) async fn force_refresh_session(&self, name: &str) -> Result<Option<SessionState>> {
        let Some(prev) = self.store.get(name) else {
            return Ok(None);
        };
        let client = self.client_for_account(prev.effective_account()).await?;
        let assignments = client.list_assignments(Some(&self.settings_store)).await?;
        if let Some(found) = assignments.iter().find(|a| a.endpoint == prev.endpoint) {
            let refreshed = self.store.refresh_session_credentials(
                name,
                &found.endpoint,
                found.runtime_proxy_info.token.clone(),
                found.runtime_proxy_info.url.clone(),
                found.runtime_proxy_info.expires_at(),
            )?;
            if let Some(ref fresh) = refreshed {
                pad::update_live_session_creds(name, &prev.url, &fresh.url, &fresh.token);
            }
            Ok(refreshed)
        } else {
            self.prune_session(name);
            Ok(None)
        }
    }

    pub(crate) async fn get_fresh_session(
        &self,
        name: &str,
        ignore_missing: bool,
    ) -> Result<Option<SessionState>> {
        let mut s_opt = self.store.get(name);
        if let Some(ref s) = s_opt {
            let needs_refresh = match s.token_expires_at {
                Some(exp) => exp - Utc::now() <= Duration::minutes(5),
                None => true,
            };
            if needs_refresh {
                s_opt = self.force_refresh_session(name).await?;
            }
        }
        if s_opt.is_none() && !ignore_missing {
            eprintln!("[colab] Session '{name}' not found.");
            std::process::exit(1);
        }
        Ok(s_opt)
    }

    /// On `HTTP 401`, forces a `list_assignments` lookup before pruning the session.
    /// - `Ok(Some(fresh))` => proxy token rotated while VM is alive; caller can retry once.
    /// - `Ok(None)` => runtime confirmed gone and pruned; caller should exit 1.
    /// - `Err(())` => non-terminal error or live assignment with unchanged creds; keep session.
    pub(crate) async fn recover_401_or_prune_terminal(
        &self,
        s: &SessionState,
        err: &anyhow::Error,
    ) -> std::result::Result<Option<SessionState>, ()> {
        if is_unauthorized_error(err) {
            match self.force_refresh_session(&s.name).await {
                Ok(fresh_opt) => {
                    let pair = fresh_opt
                        .as_ref()
                        .map(|f| (f.url.as_str(), f.token.as_str()));
                    match plan_unauthorized_recovery(&s.url, &s.token, pair) {
                        UnauthorizedRecoveryPlan::RetryWithRotatedCreds => Ok(fresh_opt),
                        UnauthorizedRecoveryPlan::KeepSessionUnpruned => Err(()),
                        UnauthorizedRecoveryPlan::PruneDeadAssignment => Ok(None),
                    }
                }
                Err(_) => Err(()),
            }
        } else if is_terminal_error(err) {
            self.prune_session(&s.name);
            Ok(None)
        } else {
            Err(())
        }
    }

    pub(crate) async fn require_fresh_session(&self, name: &str) -> Result<SessionState> {
        match self.get_fresh_session(name, false).await? {
            Some(s) => Ok(s),
            None => anyhow::bail!("Session '{name}' not found."),
        }
    }

    pub(crate) async fn create_session(
        &self,
        name: String,
        hardware: &HardwareArgs,
        via: Option<&str>,
    ) -> Result<SessionState> {
        state::validate_session_name(&name)?;
        let targets = hardware.targets();
        if hardware.high_mem {
            for target in targets
                .iter()
                .filter(|target| !target.accelerator.supports_high_mem())
            {
                eprintln!(
                    "[colab] --high-mem ignored for {}: this accelerator offers one machine shape.",
                    target.accelerator.as_str()
                );
            }
        }

        eprintln!("[colab] Creating session '{name}'...");
        let client = self.client().await?;
        let policy = AssignPolicy {
            retries: hardware.retries.unwrap_or(1),
            wait: std::time::Duration::try_from_secs_f64(hardware.wait)?,
        };
        let (
            (endpoint, rpi),
            AllocationTarget {
                variant,
                accelerator,
                shape,
            },
        ) = client.assign(&targets, policy).await?;

        let account_tag = (self.active_account.alias != DEFAULT_USER_ID)
            .then(|| self.active_account.alias.clone());
        let s = SessionState {
            name: name.clone(),
            token: rpi.token.clone(),
            url: rpi.url.clone(),
            endpoint: endpoint.clone(),
            token_expires_at: Some(rpi.expires_at()),
            variant: variant.as_str().to_string(),
            accelerator: accelerator.as_str().to_string(),
            machine_shape: shape.name().to_string(),
            kernel_id: None,
            session_id: None,
            last_execution: None,
            running: None,
            account: account_tag,
        };

        self.store.add(&s)?;
        pad::clear_local_pad_bridge_info(&name);
        let mut ev = json!({
            "endpoint": endpoint,
            "variant": s.variant,
            "accelerator": s.accelerator,
            "machine_shape": s.machine_shape,
            "account": s.effective_account(),
        });
        if let Some(v) = via {
            ev["via"] = Value::String(v.to_string());
        }
        self.history.log_event(&name, "session_created", ev);
        Ok(s)
    }

    pub(crate) async fn stop_one(&self, name: &str, s: &SessionState, reason: &str) -> Result<()> {
        eprintln!("[colab] Stopping session '{name}'...");
        if s.kernel_id.is_some() {
            let rt = ColabRuntime::new(
                self.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );
            let _ = rt.shutdown_kernel().await;
        }
        if let Some((pad_kid, pad_sid)) = pad::load_persisted_pad_kernel_ids(name, &s.url) {
            if Some(pad_kid.as_str()) != s.kernel_id.as_deref() {
                let pad_rt =
                    ColabRuntime::new(self.http.clone(), &s.url, &s.token, Some(pad_kid), pad_sid);
                let _ = pad_rt.shutdown_kernel().await;
            }
        }
        let client = self.client_for_account(s.effective_account()).await?;
        client.unassign(&s.endpoint).await?;
        self.store.remove(name)?;
        pad::clear_local_pad_bridge_info(name);
        self.history
            .log_event(name, "session_terminated", json!({ "reason": reason }));
        Ok(())
    }

    pub(crate) async fn execute_logout(&self, target_query: Option<&str>, all: bool) -> Result<()> {
        if self.auth_provider == AuthProvider::Adc {
            println!(
                "[colab] Using --auth=adc. Run 'gcloud auth application-default revoke' to sign out."
            );
            return Ok(());
        }
        let settings = self.settings_store.load();
        if all {
            let mut targets: BTreeSet<String> = settings.accounts.keys().cloned().collect();
            targets.insert(DEFAULT_USER_ID.to_string());
            let mut removed_any = false;
            for acc in &targets {
                if clear_oauth_token_for_account(acc)? {
                    removed_any = true;
                }
            }
            let _ = self.settings_store.update(|st| {
                st.public_api_supported = None;
                st.tunnel_api_supported = None;
                st.preferred_user = None;
                st.last_user = None;
                for meta in st.accounts.values_mut() {
                    meta.public_api_supported = None;
                    meta.tunnel_api_supported = None;
                }
                Ok(())
            });
            let active_count = self.store.clear_all_proxy_tokens().unwrap_or(0);
            println!(
                "{}",
                if removed_any {
                    "[colab] Logged out of all accounts."
                } else {
                    "[colab] Already logged out."
                }
            );
            if active_count > 0 {
                eprintln!(
                    "[colab] Warning: {active_count} local session(s) may still be running remotely."
                );
            }
            return Ok(());
        }

        let target_acc = match target_query {
            Some(q) => resolve_account_identifier(&settings, q)?,
            None => self.active_account.alias.clone(),
        };
        let removed = clear_oauth_token_for_account(&target_acc)?;
        println!(
            "{}",
            if removed {
                if target_acc == DEFAULT_USER_ID && settings.accounts.len() <= 1 {
                    "[colab] Logged out.".to_string()
                } else {
                    format!("[colab] Logged out account '{target_acc}'.")
                }
            } else {
                "[colab] Already logged out.".to_string()
            }
        );
        let fallback_next = settings
            .accounts
            .keys()
            .find(|k| *k != &target_acc && has_keyring_token_for_account(k))
            .cloned()
            .or_else(|| {
                (target_acc != DEFAULT_USER_ID && has_keyring_token_for_account(DEFAULT_USER_ID))
                    .then(|| DEFAULT_USER_ID.to_string())
            });
        let target_copy = target_acc.clone();
        let _ = self.settings_store.update(|st| {
            if target_copy == DEFAULT_USER_ID {
                st.public_api_supported = None;
                st.tunnel_api_supported = None;
            }
            if let Some(meta) = st.accounts.get_mut(&target_copy) {
                meta.public_api_supported = None;
                meta.tunnel_api_supported = None;
            }
            if st.preferred_user.as_deref() == Some(target_copy.as_str()) {
                st.preferred_user = None;
            }
            if st.last_user.as_deref() == Some(target_copy.as_str()) {
                st.last_user = fallback_next;
            }
            Ok(())
        });

        let active_count = self
            .store
            .clear_proxy_tokens_for_account(&target_acc)
            .unwrap_or(0);
        if active_count > 0 {
            eprintln!(
                "[colab] Warning: {active_count} local session(s) may still be running on account '{target_acc}'."
            );
        }
        Ok(())
    }

    pub(crate) fn execute_secret_action(&self, action: SecretAction, top_json: bool) -> Result<()> {
        match action {
            SecretAction::Set {
                key,
                value,
                stdin,
                global,
            } => {
                state::validate_secret_key(&key)?;
                let secret_val = match value {
                    Some(v) => {
                        anyhow::ensure!(!stdin, "Pass either `<VALUE>` or `--stdin`, not both.");
                        v
                    }
                    None if stdin || !io::stdin().is_terminal() => {
                        let mut buf = String::new();
                        io::stdin().read_to_string(&mut buf)?;
                        buf.trim_end_matches(['\r', '\n']).to_string()
                    }
                    None => {
                        eprint!("Enter secret value for {key}: ");
                        io::stderr().flush()?;
                        let mut line = String::new();
                        io::stdin().read_line(&mut line)?;
                        line.trim_end_matches(['\r', '\n']).to_string()
                    }
                };
                let scope = (!global).then_some(self.active_account.alias.as_str());
                set_secret_value(&self.settings_store, scope, &key, &secret_val)?;
                println!(
                    "[colab] Stored secret '{key}' in OS keyring (scope: {}). Available via `os.environ[{key:?}]` and `google.colab.userdata.get({key:?})`.",
                    match scope {
                        Some(acc) => format!("user:{acc}"),
                        None => "global".to_string(),
                    }
                );
            }
            SecretAction::List {
                global,
                json: sub_json,
            } => {
                let settings = self.settings_store.load();
                let entries = if global {
                    list_global_secrets(&settings)
                } else {
                    list_secrets_for_account(&settings, &self.active_account.alias)
                };
                if top_json || sub_json {
                    println!("{}", serde_json::to_string_pretty(&entries)?);
                } else if entries.is_empty() {
                    if global {
                        println!(
                            "[colab] No global secrets configured. Add one with `colab secret set <KEY> --global`."
                        );
                    } else {
                        println!(
                            "[colab] No secrets configured for account '{}'. Add one with `colab secret set <KEY>`.",
                            self.active_account.alias
                        );
                    }
                } else {
                    if global {
                        println!("[colab] Global Secrets (shared fallback across all accounts):");
                    } else {
                        println!(
                            "[colab] Effective Secrets for '{}' (auto-injected into exec/run/repl):",
                            self.active_account.alias
                        );
                    }
                    for e in &entries {
                        let note = if e.overrides_global {
                            " (overrides global)"
                        } else {
                            ""
                        };
                        let kr = if e.stored_in_keyring {
                            "keyring:ok"
                        } else {
                            "keyring:missing"
                        };
                        println!("  {:24} | {:14} | {kr}{note}", e.key, e.scope);
                    }
                }
            }
            SecretAction::Get {
                key,
                reveal,
                global,
            } => {
                state::validate_secret_key(&key)?;
                let acc = self.active_account.alias.as_str();
                let (scope, val_opt) = if global {
                    ("global".to_string(), get_secret_from_keyring(None, &key))
                } else if let Some(v) = get_secret_from_keyring(Some(acc), &key) {
                    (format!("user:{acc}"), Some(v))
                } else if let Some(v) = get_secret_from_keyring(None, &key) {
                    ("global".to_string(), Some(v))
                } else {
                    ("none".to_string(), None)
                };
                let Some(val) = val_opt else {
                    if global {
                        anyhow::bail!("Secret '{key}' not found in global scope.");
                    } else {
                        anyhow::bail!(
                            "Secret '{key}' not found in account '{acc}' or global scope."
                        );
                    }
                };
                if reveal {
                    println!("{val}");
                } else {
                    println!(
                        "{key}: <hidden, {} bytes, scope={scope}> (pass --reveal to print value)",
                        val.len()
                    );
                }
            }
            SecretAction::Rm { key, global } => {
                let scope = (!global).then_some(self.active_account.alias.as_str());
                let removed = remove_secret_value(&self.settings_store, scope, &key)?;
                if removed {
                    println!(
                        "[colab] Removed secret '{key}' from {} scope.",
                        match scope {
                            Some(acc) => format!("user:{acc}"),
                            None => "global".to_string(),
                        }
                    );
                } else {
                    println!("[colab] Secret '{key}' was not present.");
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn print_whoami_or_status(&self, want_json: bool) -> Result<()> {
        let account = self.active_account.alias.as_str();
        let token = get_access_token_for_account(
            &self.http,
            self.oauth_cfg_path.as_deref(),
            self.auth_provider,
            account,
            true,
            Some(&self.settings_store),
        )
        .await?;
        let info = fetch_tokeninfo(&self.http, &token).await?;
        let settings = self.settings_store.load();
        let qp = quota_project_for_account(self.auth_provider, Some(&settings), Some(account));

        if let Some(ref em) = info.email {
            if self.auth_provider == AuthProvider::Oauth2 {
                let em_copy = em.clone();
                let acc_copy = account.to_string();
                let _ = self.settings_store.update(|st| {
                    if st.accounts.contains_key(&acc_copy) || acc_copy != DEFAULT_USER_ID {
                        st.accounts.entry(acc_copy).or_default().email = Some(em_copy);
                    }
                    Ok(())
                });
            }
        }

        if want_json {
            let doc = json!({
                "account": account,
                "resolution_source": self.active_account.source.as_str(),
                "auth_provider": self.auth_provider.as_str(),
                "email": info.email,
                "audience": info.audience,
                "expires_in_secs": info.expires_in_secs,
                "quota_project": qp,
                "preferred_user": settings.preferred_user,
                "last_user": settings.last_user,
                "scopes": info.scopes,
            });
            println!("{}", serde_json::to_string_pretty(&doc)?);
            return Ok(());
        }

        let email = info
            .email
            .as_deref()
            .unwrap_or("<unavailable: token has no userinfo.email scope>");
        let aud = info.audience.as_deref().unwrap_or("<none>");
        let exp_str = info
            .expires_in_secs
            .map(|secs| format!("{}m", secs / 60))
            .unwrap_or_else(|| "<unknown>".to_string());

        println!(
            "Account:       {} (via {})",
            account,
            self.active_account.source.as_str()
        );
        println!("Auth provider: {}", self.auth_provider.as_str());
        println!("Email:         {email}");
        if let Some(proj) = qp {
            println!("Quota project: {proj}");
        }
        println!("Audience:      {aud}");
        println!("Expires in:    {exp_str}");
        if info.scopes.is_empty() {
            println!("Scopes:        <none>");
        } else {
            println!("Scopes:");
            for sc in &info.scopes {
                println!("  - {sc}");
            }
        }
        Ok(())
    }

    pub(crate) async fn run_vm_auth(&self, session: Option<&str>) -> Result<()> {
        let name = self.resolve_session_name(session).await?;
        let s = self.require_fresh_session(&name).await?;
        let code = VM_AUTH_PY;
        println!("[colab] Starting Google Auth flow on {name}...");
        let mut rt = ColabRuntime::new(
            self.http.clone(),
            &s.url,
            &s.token,
            s.kernel_id.clone(),
            s.session_id.clone(),
        );
        let mut hook = |out: &Value| render_output_item(out, None, false);
        let auth_res = rt
            .execute_code(code, true, Some(600.0), Some(&mut hook), None)
            .await;
        self.sync_runtime_kernel_state(&name, &rt)?;
        let outputs = auth_res?;
        self.history.log_event(
            &name,
            "automation_result",
            json!({ "op": "auth", "outputs": outputs }),
        );
        exit_on_kernel_error(&outputs);
        Ok(())
    }
}
