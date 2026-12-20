use crate::state::{
    default_colab_dir, expand_tilde, validate_secret_key, validate_user_alias, AccountMeta,
    Settings, SettingsStore, DEFAULT_USER_ID,
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Duration, Utc};
use clap::ValueEnum;
use fs2::FileExt;
use keyring::Entry;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex as StdMutex, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{timeout, Duration as TokioDuration};
use url::Url;
use uuid::Uuid;

const BUNDLED_OAUTH_CONFIG: &str = r#"{
 "installed": {
   "client_id": "764086051850-6qr4p6gpi6hn506pt8ejuq83di341hur.apps.googleusercontent.com",
   "project_id": "colab-cli",
   "auth_uri": "https://accounts.google.com/o/oauth2/auth",
   "token_uri": "https://oauth2.googleapis.com/token",
   "auth_provider_x509_cert_url": "https://www.googleapis.com/oauth2/v1/certs",
   "client_secret": "d-FL95Q19q7MQmFpd7hHD0Ty",
   "redirect_uris": ["http://localhost"]
 }
}"#;

const REMOTE_REDIRECT_URI: &str = "https://sdk.cloud.google.com/applicationdefaultauthcode.html";
const KEYRING_SERVICE_NAME: &str = "google-colab-cli";
const KEYRING_USERNAME: &str = "oauth_token";
const WINCRED_MAX_BLOB_BYTES: usize = 2560;
const TOKEN_HTTP_TIMEOUT_SECS: u64 = 20;
const DEFAULT_TOKEN_TTL_SECS: i64 = 3600;

static NONINTERACTIVE_AUTH: AtomicBool = AtomicBool::new(false);

pub fn set_noninteractive_mode(enabled: bool) {
    NONINTERACTIVE_AUTH.store(enabled, Ordering::Relaxed);
}

pub fn is_noninteractive_mode() -> bool {
    NONINTERACTIVE_AUTH.load(Ordering::Relaxed)
}

pub const PUBLIC_SCOPES: &[&str] = &[
    "openid",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/colaboratory",
    "https://www.googleapis.com/auth/drive.file",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AuthProvider {
    Oauth2,
    Adc,
}

impl AuthProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthProvider::Oauth2 => "oauth2",
            AuthProvider::Adc => "adc",
        }
    }
}

#[derive(Debug, Deserialize)]
struct ClientConfigWrapper {
    installed: Option<InstalledClientConfig>,
    web: Option<InstalledClientConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct InstalledClientConfig {
    client_id: String,
    client_secret: String,
    #[serde(default = "default_auth_uri")]
    auth_uri: String,
    #[serde(default = "default_token_uri")]
    token_uri: String,
}

fn default_auth_uri() -> String {
    "https://accounts.google.com/o/oauth2/auth".to_string()
}
fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".to_string()
}

/// Compatible JSON schema with Python's `google.oauth2.credentials.Credentials.to_json()`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizedUserToken {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default = "default_token_uri")]
    pub token_uri: String,
    pub client_id: String,
    pub client_secret: String,
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    #[serde(default)]
    pub expiry: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
struct TokenExchangeResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
}

fn legacy_token_path() -> Option<PathBuf> {
    default_colab_dir().ok().map(|d| d.join("token.json"))
}

fn remove_legacy_token() -> bool {
    if let Some(p) = legacy_token_path() {
        if p.exists() {
            return fs::remove_file(p).is_ok();
        }
    }
    false
}

fn oauth_token_cache() -> &'static StdMutex<HashMap<String, AuthorizedUserToken>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, AuthorizedUserToken>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn oauth_refresh_mutex() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

struct OauthRefreshFileGuard(fs::File);

impl Drop for OauthRefreshFileGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

async fn acquire_cross_process_oauth_lock() -> Option<OauthRefreshFileGuard> {
    let dir = default_colab_dir().ok()?;
    let lock_path = dir.join("oauth-refresh.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .ok()?;
    for _ in 0..300 {
        if file.try_lock_exclusive().is_ok() {
            return Some(OauthRefreshFileGuard(file));
        }
        tokio::time::sleep(TokioDuration::from_millis(50)).await;
    }
    None
}

fn decode_keyring_blob(
    bytes: &[u8],
) -> std::result::Result<AuthorizedUserToken, serde_json::Error> {
    match serde_json::from_slice::<AuthorizedUserToken>(bytes) {
        Ok(tok) => Ok(tok),
        Err(utf8_err) => {
            if bytes.len() >= 2 && bytes.len().is_multiple_of(2) {
                let u16_units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .collect();
                if let Ok(decoded) = String::from_utf16(&u16_units) {
                    let trimmed = decoded.trim_end_matches('\0');
                    if let Ok(tok) = serde_json::from_str::<AuthorizedUserToken>(trimmed) {
                        return Ok(tok);
                    }
                }
            }
            Err(utf8_err)
        }
    }
}

fn encode_keyring_payload_bounded(tok: &AuthorizedUserToken, max_bytes: usize) -> Result<Vec<u8>> {
    let full = serde_json::to_vec(tok)?;
    if full.len() <= max_bytes {
        return Ok(full);
    }

    let without_scopes = AuthorizedUserToken {
        scopes: None,
        ..tok.clone()
    };
    let no_scopes_bytes = serde_json::to_vec(&without_scopes)?;
    if no_scopes_bytes.len() <= max_bytes {
        return Ok(no_scopes_bytes);
    }

    let compact = AuthorizedUserToken {
        token: None,
        refresh_token: tok.refresh_token.clone(),
        token_uri: tok.token_uri.clone(),
        client_id: tok.client_id.clone(),
        client_secret: tok.client_secret.clone(),
        scopes: None,
        expiry: None,
    };
    Ok(serde_json::to_vec(&compact)?)
}

fn normalize_account_key(account: &str) -> String {
    let trimmed = account.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        DEFAULT_USER_ID.to_string()
    } else {
        trimmed
    }
}

pub fn oauth_keyring_username(account: &str) -> String {
    let norm = normalize_account_key(account);
    if norm == DEFAULT_USER_ID {
        KEYRING_USERNAME.to_string()
    } else {
        format!("{KEYRING_USERNAME}:{norm}")
    }
}

pub fn secret_keyring_username(account_scope: Option<&str>, key: &str) -> String {
    match account_scope.map(normalize_account_key) {
        Some(acc) => format!("secret:{acc}:{key}"),
        None => format!("secret:*:{key}"),
    }
}

fn oauth_cache_slot(account: &str, client_id: &str) -> String {
    format!("{}::{client_id}", normalize_account_key(account))
}

pub fn has_keyring_token_for_account(account: &str) -> bool {
    let uname = oauth_keyring_username(account);
    let Ok(entry) = Entry::new(KEYRING_SERVICE_NAME, &uname) else {
        return false;
    };
    match entry.get_secret() {
        Ok(raw) => !raw.is_empty(),
        Err(keyring::Error::NoEntry) => false,
        Err(_) => entry.get_password().is_ok_and(|s| !s.is_empty()),
    }
}

fn get_keyring_token_for_account(account: &str) -> Option<AuthorizedUserToken> {
    let uname = oauth_keyring_username(account);
    let entry = match Entry::new(KEYRING_SERVICE_NAME, &uname) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("[colab] Warning: Could not initialize OS keyring ({err}).");
            return None;
        }
    };
    match entry.get_secret() {
        Ok(raw) => match decode_keyring_blob(&raw) {
            Ok(tok) => Some(tok),
            Err(err) => {
                eprintln!(
                    "[colab] Warning: Stored keyring OAuth token for '{account}' is corrupt ({err}); re-authentication may be required."
                );
                None
            }
        },
        Err(keyring::Error::NoEntry) => None,
        Err(secret_err) => match entry.get_password() {
            Ok(raw_str) => serde_json::from_str(&raw_str).ok(),
            Err(keyring::Error::NoEntry) => None,
            Err(_) => {
                eprintln!(
                    "[colab] Warning: Could not read OAuth token from OS keyring ({secret_err})."
                );
                None
            }
        },
    }
}

fn save_keyring_token_for_account(account: &str, tok: &AuthorizedUserToken) -> Result<()> {
    let uname = oauth_keyring_username(account);
    let entry = Entry::new(KEYRING_SERVICE_NAME, &uname)?;
    let payload = encode_keyring_payload_bounded(tok, WINCRED_MAX_BLOB_BYTES)?;
    match entry.set_secret(&payload) {
        Ok(()) => Ok(()),
        Err(keyring::Error::TooLong(..)) => {
            let compact = encode_keyring_payload_bounded(
                &AuthorizedUserToken {
                    token: None,
                    scopes: None,
                    expiry: None,
                    ..tok.clone()
                },
                WINCRED_MAX_BLOB_BYTES,
            )?;
            entry.set_secret(&compact)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

pub fn clear_oauth_token_for_account(account: &str) -> Result<bool> {
    let norm = normalize_account_key(account);
    let prefix = format!("{norm}::");
    if let Ok(mut guard) = oauth_token_cache().lock() {
        guard.retain(|k, _| !k.starts_with(&prefix));
    }
    let removed_legacy = if norm == DEFAULT_USER_ID {
        remove_legacy_token()
    } else {
        false
    };
    let uname = oauth_keyring_username(&norm);
    let mut removed_keyring = false;
    if let Ok(entry) = Entry::new(KEYRING_SERVICE_NAME, &uname) {
        match entry.delete_credential() {
            Ok(()) => removed_keyring = true,
            Err(keyring::Error::NoEntry) => {}
            Err(e) => bail!("Keyring delete error: {e}"),
        }
    }
    Ok(removed_legacy || removed_keyring)
}

#[allow(dead_code)]
pub fn clear_oauth_token() -> Result<bool> {
    clear_oauth_token_for_account(DEFAULT_USER_ID)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountResolutionSource {
    CliOrEnv,
    PreferredUser,
    LastUser,
    SingleAccount,
    Default,
}

impl AccountResolutionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CliOrEnv => "cli/env",
            Self::PreferredUser => "preferred_user",
            Self::LastUser => "last_user",
            Self::SingleAccount => "single_account",
            Self::Default => "default",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAccount {
    pub alias: String,
    pub source: AccountResolutionSource,
}

pub fn resolve_account_identifier(settings: &Settings, query: &str) -> Result<String> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        bail!("User account identifier cannot be empty.");
    }
    if q == DEFAULT_USER_ID || settings.accounts.contains_key(&q) {
        return Ok(q);
    }
    for (alias, meta) in &settings.accounts {
        if meta
            .email
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(&q))
        {
            return Ok(alias.clone());
        }
    }
    let mut prefix_hits: Vec<String> = settings
        .accounts
        .iter()
        .filter_map(|(alias, meta)| {
            let alias_hit = alias.starts_with(&q);
            let email_hit = meta
                .email
                .as_deref()
                .is_some_and(|e| e.to_ascii_lowercase().starts_with(&q));
            (alias_hit || email_hit).then(|| alias.clone())
        })
        .collect();
    prefix_hits.sort();
    prefix_hits.dedup();
    if prefix_hits.len() == 1 {
        return Ok(prefix_hits.remove(0));
    }
    if prefix_hits.len() > 1 {
        bail!(
            "Ambiguous user '{query}'; matches multiple configured accounts: {}",
            prefix_hits.join(", ")
        );
    }
    validate_user_alias(&q)
}

pub fn resolve_active_account_with_env(
    settings: &Settings,
    cli_user: Option<&str>,
    env_account: Option<&str>,
) -> Result<ResolvedAccount> {
    if let Some(u) = cli_user.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(ResolvedAccount {
            alias: resolve_account_identifier(settings, u)?,
            source: AccountResolutionSource::CliOrEnv,
        });
    }
    if let Some(e) = env_account.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(ResolvedAccount {
            alias: resolve_account_identifier(settings, e)?,
            source: AccountResolutionSource::CliOrEnv,
        });
    }
    if let Some(ref pref) = settings.preferred_user {
        if !pref.trim().is_empty() {
            return Ok(ResolvedAccount {
                alias: resolve_account_identifier(settings, pref)?,
                source: AccountResolutionSource::PreferredUser,
            });
        }
    }
    if let Some(ref last) = settings.last_user {
        if !last.trim().is_empty() {
            return Ok(ResolvedAccount {
                alias: resolve_account_identifier(settings, last)?,
                source: AccountResolutionSource::LastUser,
            });
        }
    }
    if settings.accounts.len() == 1 {
        if let Some(sole) = settings.accounts.keys().next() {
            if sole == DEFAULT_USER_ID || !has_keyring_token_for_account(DEFAULT_USER_ID) {
                return Ok(ResolvedAccount {
                    alias: sole.clone(),
                    source: AccountResolutionSource::SingleAccount,
                });
            }
        }
    }
    Ok(ResolvedAccount {
        alias: DEFAULT_USER_ID.to_string(),
        source: AccountResolutionSource::Default,
    })
}

pub fn resolve_active_account(
    settings: &Settings,
    cli_user: Option<&str>,
) -> Result<ResolvedAccount> {
    let env_acc = std::env::var("COLAB_ACCOUNT").ok();
    resolve_active_account_with_env(settings, cli_user, env_acc.as_deref())
}

pub fn derive_alias_from_email(
    email: &str,
    existing: &BTreeMap<String, AccountMeta>,
    reserve_default: bool,
) -> String {
    let (local_raw, domain_raw) = email.trim().split_once('@').unwrap_or((email.trim(), ""));
    let sanitize = |s: &str| -> String {
        let mut out = String::new();
        for ch in s.chars() {
            let lower = ch.to_ascii_lowercase();
            if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_') {
                out.push(lower);
            } else if ch == '.' && !out.is_empty() && !out.ends_with('.') {
                out.push('.');
            } else if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
        }
        while out.ends_with(['.', '_', '-']) {
            out.pop();
        }
        if out
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric())
        {
            out.insert(0, 'u');
        }
        if matches!(out.as_str(), "" | "all" | "*") {
            "user".to_string()
        } else {
            out.chars().take(48).collect()
        }
    };
    let is_taken = |cand: &str| -> bool {
        if reserve_default && cand == DEFAULT_USER_ID {
            return true;
        }
        existing.get(cand).is_some_and(|m| {
            m.email
                .as_deref()
                .is_none_or(|e| !e.eq_ignore_ascii_case(email.trim()))
        })
    };

    let base = validate_user_alias(&sanitize(local_raw)).unwrap_or_else(|_| "user".to_string());
    if !is_taken(&base) {
        return base;
    }
    let dom_stem = domain_raw.split('.').next().unwrap_or("");
    if !dom_stem.is_empty() {
        let with_dom = format!("{base}_{}", sanitize(dom_stem));
        if let Ok(valid) = validate_user_alias(&with_dom) {
            if !is_taken(&valid) {
                return valid;
            }
        }
    }
    for idx in 2..=99 {
        let cand = format!("{base}_{idx}");
        if let Ok(valid) = validate_user_alias(&cand) {
            if !is_taken(&valid) {
                return valid;
            }
        }
    }
    format!("user_{}", &Uuid::new_v4().simple().to_string()[..6])
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenIdentityInfo {
    pub email: Option<String>,
    pub audience: Option<String>,
    pub expires_in_secs: Option<i64>,
    pub scopes: Vec<String>,
}

pub async fn fetch_tokeninfo(http: &Client, access_token: &str) -> Result<TokenIdentityInfo> {
    let info: serde_json::Value = http
        .post("https://oauth2.googleapis.com/tokeninfo")
        .timeout(std::time::Duration::from_secs(TOKEN_HTTP_TIMEOUT_SECS))
        .form(&[("access_token", access_token)])
        .send()
        .await
        .map_err(|e| e.without_url())?
        .error_for_status()
        .map_err(|e| e.without_url())
        .context("tokeninfo lookup failed")?
        .json()
        .await
        .map_err(|e| e.without_url())?;

    let email = info["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let audience = info["audience"]
        .as_str()
        .or_else(|| info["aud"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let expires_in_secs = info["expires_in"]
        .as_str()
        .and_then(|s| s.parse::<i64>().ok())
        .or_else(|| info["expires_in"].as_i64());
    let mut scopes: Vec<String> = info["scope"]
        .as_str()
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    scopes.sort_unstable();

    Ok(TokenIdentityInfo {
        email,
        audience,
        expires_in_secs,
        scopes,
    })
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SecretListEntry {
    pub key: String,
    pub scope: String,
    pub overrides_global: bool,
    pub stored_in_keyring: bool,
}

pub fn set_secret_value(
    settings_store: &SettingsStore,
    account_scope: Option<&str>,
    key: &str,
    value: &str,
) -> Result<()> {
    let clean_key = validate_secret_key(key)?.to_string();
    let norm_acc = match account_scope {
        Some(raw) => Some(validate_user_alias(raw)?),
        None => None,
    };
    let uname = secret_keyring_username(norm_acc.as_deref(), &clean_key);
    let entry = Entry::new(KEYRING_SERVICE_NAME, &uname)?;
    entry.set_secret(value.as_bytes())?;

    settings_store.update(|s| {
        match &norm_acc {
            Some(acc) => {
                let meta = s.accounts.entry(acc.clone()).or_default();
                if !meta.secret_keys.contains(&clean_key) {
                    meta.secret_keys.push(clean_key.clone());
                }
            }
            None => {
                if !s.global_secret_keys.contains(&clean_key) {
                    s.global_secret_keys.push(clean_key.clone());
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}

pub fn remove_secret_value(
    settings_store: &SettingsStore,
    account_scope: Option<&str>,
    key: &str,
) -> Result<bool> {
    let clean_key = validate_secret_key(key)?.to_string();
    let norm_acc = match account_scope {
        Some(raw) => Some(validate_user_alias(raw)?),
        None => None,
    };
    let uname = secret_keyring_username(norm_acc.as_deref(), &clean_key);
    let mut removed_kr = false;
    if let Ok(entry) = Entry::new(KEYRING_SERVICE_NAME, &uname) {
        match entry.delete_credential() {
            Ok(()) => removed_kr = true,
            Err(keyring::Error::NoEntry) => {}
            Err(e) => bail!("Keyring delete error: {e}"),
        }
    }
    let mut removed_idx = false;
    settings_store.update(|s| {
        match &norm_acc {
            Some(acc) => {
                if let Some(meta) = s.accounts.get_mut(acc) {
                    let before = meta.secret_keys.len();
                    meta.secret_keys.retain(|k| k != &clean_key);
                    removed_idx = meta.secret_keys.len() < before;
                }
            }
            None => {
                let before = s.global_secret_keys.len();
                s.global_secret_keys.retain(|k| k != &clean_key);
                removed_idx = s.global_secret_keys.len() < before;
            }
        }
        Ok(())
    })?;
    Ok(removed_kr || removed_idx)
}

pub fn get_secret_from_keyring(account_scope: Option<&str>, key: &str) -> Option<String> {
    let uname = secret_keyring_username(account_scope, key);
    let entry = Entry::new(KEYRING_SERVICE_NAME, &uname).ok()?;
    match entry.get_secret() {
        Ok(bytes) => String::from_utf8(bytes).ok(),
        Err(keyring::Error::NoEntry) => None,
        Err(_) => entry.get_password().ok(),
    }
}

pub fn load_effective_secrets_for_account(
    settings: &Settings,
    account: &str,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in &settings.global_secret_keys {
        if let Some(val) = get_secret_from_keyring(None, key) {
            out.insert(key.clone(), val);
        }
    }
    let norm = normalize_account_key(account);
    if let Some(meta) = settings.accounts.get(&norm) {
        for key in &meta.secret_keys {
            if let Some(val) = get_secret_from_keyring(Some(&norm), key) {
                out.insert(key.clone(), val);
            }
        }
    }
    out
}

pub fn list_secrets_for_account(settings: &Settings, account: &str) -> Vec<SecretListEntry> {
    let norm = normalize_account_key(account);
    let global_set: BTreeSet<&str> = settings
        .global_secret_keys
        .iter()
        .map(String::as_str)
        .collect();
    let user_set: BTreeSet<&str> = settings
        .accounts
        .get(&norm)
        .map(|m| m.secret_keys.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let mut all_keys: BTreeSet<&str> = global_set.union(&user_set).copied().collect();
    let mut entries = Vec::with_capacity(all_keys.len());
    for key in std::mem::take(&mut all_keys) {
        if user_set.contains(key) {
            entries.push(SecretListEntry {
                key: key.to_string(),
                scope: format!("user:{norm}"),
                overrides_global: global_set.contains(key),
                stored_in_keyring: get_secret_from_keyring(Some(&norm), key).is_some(),
            });
        } else {
            entries.push(SecretListEntry {
                key: key.to_string(),
                scope: "global".to_string(),
                overrides_global: false,
                stored_in_keyring: get_secret_from_keyring(None, key).is_some(),
            });
        }
    }
    entries
}

pub fn list_global_secrets(settings: &Settings) -> Vec<SecretListEntry> {
    let global_set: BTreeSet<&str> = settings
        .global_secret_keys
        .iter()
        .map(String::as_str)
        .collect();
    let mut entries = Vec::with_capacity(global_set.len());
    for key in global_set {
        entries.push(SecretListEntry {
            key: key.to_string(),
            scope: "global".to_string(),
            overrides_global: false,
            stored_in_keyring: get_secret_from_keyring(None, key).is_some(),
        });
    }
    entries
}

fn load_client_config(config_path: Option<&str>) -> Result<InstalledClientConfig> {
    let raw = if let Some(p) = config_path {
        let expanded = expand_tilde(p);
        fs::read_to_string(&expanded).with_context(|| {
            format!(
                "Failed to read OAuth client config '{}'",
                expanded.display()
            )
        })?
    } else {
        BUNDLED_OAUTH_CONFIG.to_string()
    };

    let wrapper: ClientConfigWrapper =
        serde_json::from_str(&raw).context("Invalid OAuth client config JSON")?;
    wrapper
        .installed
        .or(wrapper.web)
        .context("Invalid client OAuth JSON config")
}

#[derive(Debug)]
enum TokenRefreshError {
    PermanentRejection(String),
    Transient(anyhow::Error),
}

async fn read_auth_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let rem = max_bytes.saturating_sub(buf.len());
        if rem == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..rem.min(chunk.len())]);
        if buf.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn classify_oauth_error_response(status: StatusCode, body: &str) -> TokenRefreshError {
    let snippet: String = body.chars().take(160).collect();
    if matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(body.trim()) {
            let code = val.get("error").and_then(|v| v.as_str()).unwrap_or("");
            if matches!(
                code,
                "invalid_grant"
                    | "invalid_client"
                    | "unauthorized_client"
                    | "invalid_request"
                    | "unsupported_grant_type"
                    | "invalid_scope"
            ) {
                return TokenRefreshError::PermanentRejection(format!(
                    "Token refresh rejected ({status}): {snippet}"
                ));
            }
        }
    }
    TokenRefreshError::Transient(anyhow::anyhow!(
        "Token refresh temporary HTTP error ({status}): {snippet}"
    ))
}

async fn refresh_user_token(
    http: &Client,
    creds: &mut AuthorizedUserToken,
) -> std::result::Result<(), TokenRefreshError> {
    let Some(refresh_token) = creds
        .refresh_token
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(TokenRefreshError::PermanentRejection(
            "Missing refresh_token".to_string(),
        ));
    };

    let form = [
        ("client_id", creds.client_id.as_str()),
        ("client_secret", creds.client_secret.as_str()),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];

    let resp = http
        .post(&creds.token_uri)
        .timeout(std::time::Duration::from_secs(TOKEN_HTTP_TIMEOUT_SECS))
        .form(&form)
        .send()
        .await
        .map_err(|e| {
            TokenRefreshError::Transient(anyhow::anyhow!(
                "Token refresh transport error: {}",
                e.without_url()
            ))
        })?;

    let status = resp.status();
    if !status.is_success() {
        let body = read_auth_body_capped(resp, 16 * 1024).await;
        return Err(classify_oauth_error_response(status, &body));
    }

    let parsed: TokenExchangeResponse = resp
        .json()
        .await
        .map_err(|e| TokenRefreshError::Transient(e.into()))?;

    creds.token = Some(parsed.access_token);
    if let Some(rt) = parsed.refresh_token.filter(|s| !s.trim().is_empty()) {
        creds.refresh_token = Some(rt);
    }
    let ttl_secs = parsed
        .expires_in
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_TOKEN_TTL_SECS);
    creds.expiry = Some(Utc::now() + Duration::seconds(ttl_secs));
    Ok(())
}

async fn wait_for_loopback_code(
    listener: TcpListener,
    redirect: &Url,
    state: &str,
) -> Result<String> {
    timeout(TokioDuration::from_secs(300), async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut request = String::new();
            let read = timeout(TokioDuration::from_secs(2), async {
                let mut reader = BufReader::new((&mut socket).take(8192));
                let n = reader.read_line(&mut request).await?;
                if n > 0 && request.ends_with("\r\n") {
                    let mut hdr = String::new();
                    loop {
                        hdr.clear();
                        let hn = reader.read_line(&mut hdr).await?;
                        if hn == 0 || hdr == "\r\n" || hdr == "\n" {
                            break;
                        }
                    }
                }
                Ok::<usize, io::Error>(n)
            })
            .await;
            if !matches!(read, Ok(Ok(_))) || !request.ends_with("\r\n") {
                continue;
            }

            let mut fields = request.split_whitespace();
            let (Some("GET"), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = socket.flush().await;
                let _ = socket.shutdown().await;
                continue;
            };
            let callback = if target.starts_with("/?") {
                redirect.join(target).ok()
            } else {
                None
            };
            if let Some(callback) = callback {
                let mut states = callback.query_pairs().filter(|(key, _)| key == "state");
                if states.next().is_some_and(|(_, value)| value == state) && states.next().is_none()
                {
                    let mut codes = callback.query_pairs().filter(|(key, _)| key == "code");
                    let result = if let Some((_, error)) =
                        callback.query_pairs().find(|(key, _)| key == "error")
                    {
                        Err(anyhow::anyhow!("Google OAuth authorization failed: {error}"))
                    } else {
                        codes
                            .next()
                            .filter(|(_, code)| !code.is_empty() && codes.next().is_none())
                            .map(|(_, code)| code.into_owned())
                            .context("OAuth callback did not contain exactly one authorization code")
                    };
                    let body = if result.is_ok() {
                        "Authorization response received. You can close this tab and return to Colab CLI."
                    } else {
                        "Authorization failed. Return to Colab CLI for details."
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.flush().await;
                    let _ = socket.shutdown().await;
                    return result;
                }
            }
            let _ = socket
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = socket.flush().await;
            let _ = socket.shutdown().await;
        }
    })
    .await
    .context("Timed out waiting for Google sign-in")?
}

async fn run_oauth_flow(http: &Client, cfg: &InstalledClientConfig) -> Result<AuthorizedUserToken> {
    let interactive_stdio =
        io::stdin().is_terminal() || io::stdout().is_terminal() || io::stderr().is_terminal();
    if is_noninteractive_mode() || !interactive_stdio {
        bail!(
            "OAuth2 credentials are missing or expired and interactive sign-in cannot run in non-interactive/ProxyCommand mode. Run 'colab whoami' in an interactive terminal first."
        );
    }

    let verifier_bytes = [*Uuid::new_v4().as_bytes(), *Uuid::new_v4().as_bytes()].concat();
    let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = Uuid::new_v4().simple().to_string();
    let headless =
        std::env::var_os("COLAB_NO_BROWSER").as_deref() == Some(std::ffi::OsStr::new("1"));
    let listener = if headless {
        None
    } else {
        match TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => Some(listener),
            Err(err) => {
                eprintln!(
                    "Could not start the local OAuth callback ({err}). Using copy-paste sign-in."
                );
                None
            }
        }
    };
    if listener.is_none() && !io::stdin().is_terminal() {
        bail!(
            "Cannot read OAuth2 authorization code from non-interactive stdin (COLAB_NO_BROWSER=1 or loopback callback unavailable). Run 'colab whoami' in an interactive terminal."
        );
    }

    let redirect = match &listener {
        Some(listener) => Url::parse(&format!("http://{}/", listener.local_addr()?))?,
        None => Url::parse(REMOTE_REDIRECT_URI)?,
    };
    let mut auth_url = Url::parse(&cfg.auth_uri)?;
    {
        let mut query = auth_url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &cfg.client_id)
            .append_pair("redirect_uri", redirect.as_str())
            .append_pair("scope", &PUBLIC_SCOPES.join(" "))
            .append_pair("prompt", "consent select_account")
            .append_pair("access_type", "offline")
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        if listener.is_none() {
            query.append_pair("token_usage", "remote");
        }
    }

    eprintln!("\nTo authorize colab-cli, visit this URL in any browser:\n\n  {auth_url}\n");
    if !headless {
        let _ = open::that(auth_url.as_str());
    }
    let code = if let Some(listener) = listener {
        wait_for_loopback_code(listener, &redirect, &state).await?
    } else {
        eprintln!("After approving, Google will display an authorization code.");
        eprint!("Enter the authorization code: ");
        io::stderr().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if input.trim().is_empty() {
            bail!("Authorization cancelled (empty code).");
        }
        input.trim().to_owned()
    };

    let form = [
        ("code", code.as_str()),
        ("client_id", cfg.client_id.as_str()),
        ("client_secret", cfg.client_secret.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("grant_type", "authorization_code"),
        ("code_verifier", verifier.as_str()),
    ];

    let tok: TokenExchangeResponse = http
        .post(&cfg.token_uri)
        .timeout(std::time::Duration::from_secs(TOKEN_HTTP_TIMEOUT_SECS))
        .form(&form)
        .send()
        .await
        .map_err(|e| e.without_url())?
        .error_for_status()
        .map_err(|e| e.without_url())
        .context("Failed exchanging authorization code")?
        .json()
        .await
        .map_err(|e| e.without_url())?;

    let ttl_secs = tok
        .expires_in
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_TOKEN_TTL_SECS);
    Ok(AuthorizedUserToken {
        token: Some(tok.access_token),
        refresh_token: tok.refresh_token.filter(|s| !s.trim().is_empty()),
        token_uri: cfg.token_uri.clone(),
        client_id: cfg.client_id.clone(),
        client_secret: cfg.client_secret.clone(),
        scopes: tok
            .scope
            .map(|s| s.split_whitespace().map(String::from).collect()),
        expiry: Some(Utc::now() + Duration::seconds(ttl_secs)),
    })
}

fn matches_client_config(
    path: Option<&str>,
    cfg: &InstalledClientConfig,
    creds: &AuthorizedUserToken,
) -> bool {
    path.is_none() || creds.client_id == cfg.client_id
}

fn is_oauth_token_fresh(c: &AuthorizedUserToken) -> bool {
    let Some(t) = c.token.as_deref() else {
        return false;
    };
    if t.is_empty() {
        return false;
    }
    match c.expiry {
        Some(exp) => exp > Utc::now() + Duration::seconds(60),
        None => false,
    }
}

pub async fn login_oauth_account(
    http: &Client,
    config_path: Option<&str>,
    requested_alias: Option<&str>,
    set_preferred: bool,
    settings_store: &SettingsStore,
) -> Result<(String, TokenIdentityInfo)> {
    let explicit_alias = match requested_alias.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_user_alias(raw)?),
        None => None,
    };
    let cfg = load_client_config(config_path)?;
    let _inproc_guard = oauth_refresh_mutex().lock().await;
    let _xproc_guard = acquire_cross_process_oauth_lock().await;

    let final_creds = run_oauth_flow(http, &cfg).await?;
    let access_tok = final_creds
        .token
        .clone()
        .context("OAuth flow completed without an access token")?;
    let info = fetch_tokeninfo(http, &access_tok)
        .await
        .unwrap_or(TokenIdentityInfo {
            email: None,
            audience: None,
            expires_in_secs: Some(DEFAULT_TOKEN_TTL_SECS),
            scopes: final_creds.scopes.clone().unwrap_or_default(),
        });

    let cur_settings = settings_store.load();
    let default_occupied = has_keyring_token_for_account(DEFAULT_USER_ID)
        || cur_settings.accounts.contains_key(DEFAULT_USER_ID);

    let chosen_alias = if let Some(alias) = explicit_alias {
        alias
    } else if let Some(ref email) = info.email {
        if let Some((existing_alias, _)) = cur_settings.accounts.iter().find(|(_, m)| {
            m.email
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(email))
        }) {
            existing_alias.clone()
        } else if !default_occupied {
            DEFAULT_USER_ID.to_string()
        } else {
            derive_alias_from_email(email, &cur_settings.accounts, default_occupied)
        }
    } else if !default_occupied {
        DEFAULT_USER_ID.to_string()
    } else {
        derive_alias_from_email("user", &cur_settings.accounts, true)
    };

    save_keyring_token_for_account(&chosen_alias, &final_creds)?;
    if chosen_alias == DEFAULT_USER_ID && config_path.is_none() {
        remove_legacy_token();
    }
    if let Ok(mut guard) = oauth_token_cache().lock() {
        guard.insert(oauth_cache_slot(&chosen_alias, &cfg.client_id), final_creds);
    }

    let email_copy = info.email.clone();
    let alias_copy = chosen_alias.clone();
    settings_store.update(|s| {
        let meta = s.accounts.entry(alias_copy.clone()).or_default();
        if email_copy.is_some() {
            meta.email = email_copy;
        }
        meta.last_login_at = Some(Utc::now());
        s.last_user = Some(alias_copy.clone());
        if set_preferred {
            s.preferred_user = Some(alias_copy);
        }
        Ok(())
    })?;

    Ok((chosen_alias, info))
}

async fn get_oauth2_access_token_for_account(
    http: &Client,
    config_path: Option<&str>,
    account: &str,
    force_refresh: bool,
    settings_store: Option<&SettingsStore>,
) -> Result<String> {
    let norm_acc = normalize_account_key(account);
    let cfg = load_client_config(config_path)?;
    let slot = oauth_cache_slot(&norm_acc, &cfg.client_id);

    if !force_refresh {
        if let Ok(guard) = oauth_token_cache().lock() {
            if let Some(cached) = guard.get(&slot) {
                if is_oauth_token_fresh(cached) {
                    if let Some(tok) = &cached.token {
                        return Ok(tok.clone());
                    }
                }
            }
        }
    }

    let _inproc_guard = oauth_refresh_mutex().lock().await;
    let _xproc_guard = acquire_cross_process_oauth_lock().await;

    if !force_refresh {
        if let Ok(guard) = oauth_token_cache().lock() {
            if let Some(cached) = guard.get(&slot) {
                if is_oauth_token_fresh(cached) {
                    if let Some(tok) = &cached.token {
                        return Ok(tok.clone());
                    }
                }
            }
        }
    }

    let mut needs_save = false;
    let mut migrated_from_legacy = false;
    let mut did_fresh_interactive_login = false;

    let mut creds = get_keyring_token_for_account(&norm_acc)
        .filter(|c| matches_client_config(config_path, &cfg, c));
    if creds.is_some() {
        if norm_acc == DEFAULT_USER_ID && config_path.is_none() {
            remove_legacy_token();
        }
    } else if norm_acc == DEFAULT_USER_ID {
        if let Some(legacy) = legacy_token_path() {
            if legacy.exists() {
                if let Ok(raw) = fs::read_to_string(&legacy) {
                    if let Ok(parsed) = serde_json::from_str::<AuthorizedUserToken>(&raw) {
                        if matches_client_config(config_path, &cfg, &parsed) {
                            creds = Some(parsed);
                            needs_save = true;
                            migrated_from_legacy = true;
                        }
                    }
                }
            }
        }
    }

    let final_creds = match creds {
        Some(c) if !force_refresh && is_oauth_token_fresh(&c) => c,
        Some(mut c) => match refresh_user_token(http, &mut c).await {
            Ok(()) => {
                needs_save = true;
                c
            }
            Err(TokenRefreshError::PermanentRejection(_)) => {
                needs_save = true;
                did_fresh_interactive_login = true;
                run_oauth_flow(http, &cfg).await?
            }
            Err(TokenRefreshError::Transient(err)) => {
                return Err(err.context(
                    "Could not refresh OAuth2 access token due to a transient network/server error (cached refresh token preserved)",
                ));
            }
        },
        None => {
            needs_save = true;
            did_fresh_interactive_login = true;
            run_oauth_flow(http, &cfg).await?
        }
    };

    if let Ok(mut guard) = oauth_token_cache().lock() {
        guard.insert(slot, final_creds.clone());
    }

    if needs_save {
        if let Err(e) = save_keyring_token_for_account(&norm_acc, &final_creds) {
            eprintln!(
                "Warning: Could not save OAuth token to Windows Credential Manager ({e}). \
               Use --auth=adc if keyring is unavailable."
            );
        } else if norm_acc == DEFAULT_USER_ID && (config_path.is_none() || migrated_from_legacy) {
            remove_legacy_token();
        }
    }

    if did_fresh_interactive_login {
        if let (Some(store), Some(ref tok)) = (settings_store, &final_creds.token) {
            let discovered_email = fetch_tokeninfo(http, tok).await.ok().and_then(|i| i.email);
            let acc_copy = norm_acc.clone();
            let _ = store.update(|s| {
                if !s.accounts.is_empty()
                    || acc_copy != DEFAULT_USER_ID
                    || discovered_email.is_some()
                {
                    let meta = s.accounts.entry(acc_copy.clone()).or_default();
                    if discovered_email.is_some() {
                        meta.email = discovered_email;
                    }
                    meta.last_login_at = Some(Utc::now());
                }
                if acc_copy != DEFAULT_USER_ID || s.last_user.is_some() {
                    s.last_user = Some(acc_copy);
                }
                Ok(())
            });
        }
    }

    final_creds
        .token
        .context("Credentials contain no valid access token")
}

fn resolve_adc_file_with_env(env_override: Option<&str>) -> Result<Option<PathBuf>> {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(raw);
        if p.is_file() {
            return Ok(Some(p));
        }
        bail!(
            "GOOGLE_APPLICATION_CREDENTIALS points to '{}', which does not exist or is not a file.",
            p.display()
        );
    }
    // Windows gcloud location: %APPDATA%\gcloud\application_default_credentials.json
    if let Some(appdata) = dirs::config_dir() {
        let win_adc = appdata
            .join("gcloud")
            .join("application_default_credentials.json");
        if win_adc.is_file() {
            return Ok(Some(win_adc));
        }
    }
    // Fallback Unix-style ~/.config/gcloud/...
    if let Some(home) = dirs::home_dir() {
        let unix_adc = home
            .join(".config")
            .join("gcloud")
            .join("application_default_credentials.json");
        if unix_adc.is_file() {
            return Ok(Some(unix_adc));
        }
    }
    Ok(None)
}

fn resolve_adc_file() -> Result<Option<PathBuf>> {
    let env_val = std::env::var("GOOGLE_APPLICATION_CREDENTIALS").ok();
    resolve_adc_file_with_env(env_val.as_deref())
}

pub fn quota_project_for_account(
    provider: AuthProvider,
    settings: Option<&Settings>,
    account: Option<&str>,
) -> Option<String> {
    ["COLAB_QUOTA_PROJECT", "GOOGLE_CLOUD_QUOTA_PROJECT"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find_map(nonempty_project)
        .or_else(|| {
            let st = settings?;
            if let Some(acc) = account {
                let norm = normalize_account_key(acc);
                if let Some(proj) = st
                    .accounts
                    .get(&norm)
                    .and_then(|m| m.quota_project.clone())
                    .and_then(nonempty_project)
                {
                    return Some(proj);
                }
            }
            st.quota_project.clone().and_then(nonempty_project)
        })
        .or_else(|| {
            if provider != AuthProvider::Adc {
                return None;
            }
            #[derive(Deserialize)]
            struct AdcQuota {
                quota_project_id: Option<String>,
            }
            let adc_path = resolve_adc_file().ok().flatten()?;
            let raw = fs::read_to_string(adc_path).ok()?;
            nonempty_project(
                serde_json::from_str::<AdcQuota>(&raw)
                    .ok()?
                    .quota_project_id?,
            )
        })
}

#[allow(dead_code)]
pub fn quota_project(provider: AuthProvider) -> Option<String> {
    quota_project_for_account(provider, None, None)
}

fn nonempty_project(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

type AdcTokenCache = HashMap<PathBuf, (String, DateTime<Utc>)>;

fn adc_token_cache() -> &'static AsyncMutex<AdcTokenCache> {
    static CACHE: OnceLock<AsyncMutex<AdcTokenCache>> = OnceLock::new();
    CACHE.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

async fn get_adc_access_token(http: &Client, force_refresh: bool) -> Result<String> {
    let Some(adc_path) = resolve_adc_file()? else {
        bail!(
            "No valid default credentials found. To authenticate, run:\n\n\
           \x20 gcloud auth application-default login \\\n\
           \x20     --scopes=openid,https://www.googleapis.com/auth/cloud-platform,\
           https://www.googleapis.com/auth/userinfo.email,\
           https://www.googleapis.com/auth/colaboratory"
        );
    };

    let mut cache_guard = adc_token_cache().lock().await;
    if !force_refresh {
        if let Some((tok, exp)) = cache_guard.get(&adc_path) {
            if !tok.is_empty() && *exp > Utc::now() + Duration::seconds(60) {
                return Ok(tok.clone());
            }
        }
    }

    let raw = fs::read_to_string(&adc_path)?;
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
        if let Some(cred_type) = val.get("type").and_then(|v| v.as_str()) {
            if cred_type != "authorized_user" {
                bail!(
                    "ADC file '{}' has credential type '{cred_type}'; colab-cli requires 'authorized_user' credentials from 'gcloud auth application-default login' (or use --auth=oauth2).",
                    adc_path.display()
                );
            }
        }
    }
    let mut creds: AuthorizedUserToken =
        serde_json::from_str(&raw).context("ADC file is not an authorized_user JSON credential")?;
    match refresh_user_token(http, &mut creds).await {
        Ok(()) => {}
        Err(TokenRefreshError::PermanentRejection(msg)) => {
            bail!("ADC credential refresh rejected: {msg}")
        }
        Err(TokenRefreshError::Transient(err)) => return Err(err),
    }
    let tok = creds
        .token
        .context("Failed minting access token from ADC")?;
    let exp = creds
        .expiry
        .unwrap_or_else(|| Utc::now() + Duration::minutes(55));
    cache_guard.insert(adc_path, (tok.clone(), exp));
    Ok(tok)
}

pub async fn get_access_token_for_account(
    http: &Client,
    config_path: Option<&str>,
    provider: AuthProvider,
    account: &str,
    force_refresh: bool,
    settings_store: Option<&SettingsStore>,
) -> Result<String> {
    match provider {
        AuthProvider::Oauth2 => {
            get_oauth2_access_token_for_account(
                http,
                config_path,
                account,
                force_refresh,
                settings_store,
            )
            .await
        }
        AuthProvider::Adc => get_adc_access_token(http, force_refresh).await,
    }
}

#[allow(dead_code)]
pub async fn get_access_token(
    http: &Client,
    config_path: Option<&str>,
    provider: AuthProvider,
    force_refresh: bool,
) -> Result<String> {
    get_access_token_for_account(
        http,
        config_path,
        provider,
        DEFAULT_USER_ID,
        force_refresh,
        None,
    )
    .await
}

#[cfg(test)]
mod client_config_tests {
    use super::*;

    #[test]
    fn explicit_config_is_required_and_must_match_cached_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let raw_path = path.to_str().unwrap();
        let missing = load_client_config(Some(raw_path)).unwrap_err();
        assert!(missing
            .to_string()
            .contains("Failed to read OAuth client config"));
        fs::write(&path, "{").unwrap();
        assert!(load_client_config(Some(raw_path)).is_err());
        fs::write(
            &path,
            r#"{"installed":{"client_id":"test-client","client_secret":"placeholder"}}"#,
        )
        .unwrap();
        let cfg = load_client_config(Some(raw_path)).unwrap();
        let mut creds: AuthorizedUserToken = serde_json::from_str(r#"{"client_id":"different","client_secret":"placeholder","token_uri":"https://example.test/token"}"#).unwrap();
        assert!(!matches_client_config(Some(raw_path), &cfg, &creds));
        assert!(matches_client_config(None, &cfg, &creds));
        creds.client_id = cfg.client_id.clone();
        assert!(matches_client_config(Some(raw_path), &cfg, &creds));
    }

    #[tokio::test]
    async fn transient_refresh_failure_preserves_refresh_token_and_permanent_400_classifies_cleanly(
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for status in ["503 Service Unavailable", "400 Bad Request"] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let pkt = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{{\"error\":\"invalid_grant\"}}  "
                );
                let _ = sock.write_all(pkt.as_bytes()).await;
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let mut creds = AuthorizedUserToken {
            token: None,
            refresh_token: Some("keep-me".to_string()),
            token_uri: format!("http://{addr}/token"),
            client_id: "cid".to_string(),
            client_secret: "csec".to_string(),
            scopes: None,
            expiry: None,
        };

        let err_503 = refresh_user_token(&http, &mut creds).await.unwrap_err();
        assert!(matches!(err_503, TokenRefreshError::Transient(_)));
        assert_eq!(creds.refresh_token.as_deref(), Some("keep-me"));

        let err_400 = refresh_user_token(&http, &mut creds).await.unwrap_err();
        assert!(matches!(err_400, TokenRefreshError::PermanentRejection(_)));
        srv.await.unwrap();

        // Non-OAuth proxy HTML 400 and OAuth `temporarily_unavailable` classify as Transient.
        assert!(matches!(
            classify_oauth_error_response(StatusCode::BAD_REQUEST, "<html>400 Proxy Error</html>"),
            TokenRefreshError::Transient(_)
        ));
        assert!(matches!(
            classify_oauth_error_response(
                StatusCode::BAD_REQUEST,
                r#"{"error":"temporarily_unavailable"}"#
            ),
            TokenRefreshError::Transient(_)
        ));
    }

    #[test]
    fn keyring_blob_codec_migrates_utf16_and_compacts_oversized_tokens_under_wincred_limit() {
        let oversized = AuthorizedUserToken {
            token: Some("ya29.".to_string() + &"A".repeat(2600)),
            refresh_token: Some("1//0refresh_token_keep_intact".to_string()),
            token_uri: default_token_uri(),
            client_id: "764086051850-test.apps.googleusercontent.com".to_string(),
            client_secret: "secret".to_string(),
            scopes: Some(PUBLIC_SCOPES.iter().map(|s| (*s).to_string()).collect()),
            expiry: Some(Utc::now() + Duration::hours(1)),
        };

        let bounded = encode_keyring_payload_bounded(&oversized, WINCRED_MAX_BLOB_BYTES).unwrap();
        assert!(
            bounded.len() <= WINCRED_MAX_BLOB_BYTES,
            "bounded payload {} exceeded WinCred cap",
            bounded.len()
        );
        let decoded = decode_keyring_blob(&bounded).unwrap();
        assert_eq!(
            decoded.refresh_token.as_deref(),
            Some("1//0refresh_token_keep_intact")
        );
        assert!(decoded.token.is_none());

        // Legacy v0.5.6 `set_password` UTF-16LE credential blob decodes cleanly.
        let legacy_json = serde_json::to_string(&decoded).unwrap();
        let utf16_bytes: Vec<u8> = legacy_json
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let from_utf16 = decode_keyring_blob(&utf16_bytes).unwrap();
        assert_eq!(from_utf16.client_id, oversized.client_id);
        assert_eq!(
            from_utf16.refresh_token.as_deref(),
            Some("1//0refresh_token_keep_intact")
        );
    }

    #[test]
    fn adc_env_override_errors_on_missing_path_instead_of_silent_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.json");
        let err = resolve_adc_file_with_env(missing.to_str()).unwrap_err();
        assert!(err
            .to_string()
            .contains("GOOGLE_APPLICATION_CREDENTIALS points to"));

        let present = dir.path().join("adc.json");
        fs::write(&present, "{}").unwrap();
        assert_eq!(
            resolve_adc_file_with_env(present.to_str()).unwrap(),
            Some(present)
        );
    }

    #[tokio::test]
    async fn loopback_callback_drains_headers_and_noninteractive_mode_blocks_browser_prompt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect = Url::parse(&format!("http://{addr}/")).unwrap();

        let client_task = tokio::spawn(async move {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /?state=st123&code=auth_code_xyz HTTP/1.1\r\nHost: {addr}\r\nUser-Agent: TestBrowser/1.0\r\nAccept: text/html\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).await.unwrap();
            resp
        });

        let code = wait_for_loopback_code(listener, &redirect, "st123")
            .await
            .unwrap();
        assert_eq!(code, "auth_code_xyz");
        let http_resp = client_task.await.unwrap();
        assert!(http_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(http_resp.contains("Authorization response received"));

        set_noninteractive_mode(true);
        let cfg = load_client_config(None).unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let err = run_oauth_flow(&http, &cfg).await.unwrap_err();
        set_noninteractive_mode(false);
        assert!(err.to_string().contains("non-interactive"));
    }

    #[test]
    fn account_resolution_honors_preferred_then_last_user_and_preserves_single_user_default() {
        assert_eq!(oauth_keyring_username("default"), "oauth_token");
        assert_eq!(oauth_keyring_username(""), "oauth_token");
        assert_eq!(oauth_keyring_username("Work"), "oauth_token:work");
        assert_eq!(
            secret_keyring_username(None, "HF_TOKEN"),
            "secret:*:HF_TOKEN"
        );
        assert_eq!(
            secret_keyring_username(Some("Work"), "HF_TOKEN"),
            "secret:work:HF_TOKEN"
        );

        let mut settings = Settings::default();
        let single = resolve_active_account_with_env(&settings, None, None).unwrap();
        assert_eq!(single.alias, "default");
        assert_eq!(single.source, AccountResolutionSource::Default);

        settings.accounts.insert(
            "default".to_string(),
            AccountMeta {
                email: Some("personal@gmail.com".to_string()),
                quota_project: Some("proj-personal".to_string()),
                ..Default::default()
            },
        );
        settings.accounts.insert(
            "work".to_string(),
            AccountMeta {
                email: Some("dev@company.no".to_string()),
                quota_project: Some("proj-work".to_string()),
                ..Default::default()
            },
        );

        // last_user applies when preferred_user is unset
        settings.last_user = Some("work".to_string());
        let via_last = resolve_active_account_with_env(&settings, None, None).unwrap();
        assert_eq!(via_last.alias, "work");
        assert_eq!(via_last.source, AccountResolutionSource::LastUser);

        // preferred_user overrides last_user
        settings.preferred_user = Some("default".to_string());
        let via_pref = resolve_active_account_with_env(&settings, None, None).unwrap();
        assert_eq!(via_pref.alias, "default");
        assert_eq!(via_pref.source, AccountResolutionSource::PreferredUser);

        // Explicit CLI/env overrides both, and matches by email or unique email prefix
        let via_email =
            resolve_active_account_with_env(&settings, Some("dev@company.no"), None).unwrap();
        assert_eq!(via_email.alias, "work");
        assert_eq!(via_email.source, AccountResolutionSource::CliOrEnv);

        let via_prefix = resolve_active_account_with_env(&settings, None, Some("dev@")).unwrap();
        assert_eq!(via_prefix.alias, "work");

        // Derive non-colliding alias when adding another account
        let derived = derive_alias_from_email("dev@other.org", &settings.accounts, true);
        assert_eq!(derived, "dev");
        let derived_collision = derive_alias_from_email("work@agency.io", &settings.accounts, true);
        assert_eq!(derived_collision, "work_agency");

        // OAuth2 quota project resolves per-account first, then global settings
        settings.quota_project = Some("proj-global".to_string());
        if std::env::var_os("COLAB_QUOTA_PROJECT").is_none()
            && std::env::var_os("GOOGLE_CLOUD_QUOTA_PROJECT").is_none()
        {
            assert_eq!(
                quota_project_for_account(AuthProvider::Oauth2, Some(&settings), Some("work"))
                    .as_deref(),
                Some("proj-work")
            );
            assert_eq!(
                quota_project_for_account(AuthProvider::Oauth2, Some(&settings), Some("other"))
                    .as_deref(),
                Some("proj-global")
            );
        }

        // Global-only secret listing includes global keys even when overridden by an account
        settings.global_secret_keys = vec![
            "__COLAB_TEST_GLOBAL_ONLY__".to_string(),
            "__COLAB_TEST_SHARED_KEY__".to_string(),
        ];
        settings
            .accounts
            .get_mut("work")
            .unwrap()
            .secret_keys
            .push("__COLAB_TEST_SHARED_KEY__".to_string());

        let merged = list_secrets_for_account(&settings, "work");
        assert_eq!(merged.len(), 2);
        let shared_merged = merged
            .iter()
            .find(|e| e.key == "__COLAB_TEST_SHARED_KEY__")
            .unwrap();
        assert_eq!(shared_merged.scope, "user:work");
        assert!(shared_merged.overrides_global);

        let globals = list_global_secrets(&settings);
        assert_eq!(globals.len(), 2);
        assert!(globals
            .iter()
            .all(|e| e.scope == "global" && !e.overrides_global));
    }
}
