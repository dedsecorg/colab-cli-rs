use crate::state::{default_colab_dir, expand_tilde};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Duration, Utc};
use clap::ValueEnum;
use fs2::FileExt;
use keyring::Entry;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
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

fn get_keyring_token() -> Option<AuthorizedUserToken> {
    let entry = match Entry::new(KEYRING_SERVICE_NAME, KEYRING_USERNAME) {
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
                    "[colab] Warning: Stored keyring OAuth token is corrupt ({err}); re-authentication may be required."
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

fn save_keyring_token(tok: &AuthorizedUserToken) -> Result<()> {
    let entry = Entry::new(KEYRING_SERVICE_NAME, KEYRING_USERNAME)?;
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

pub fn clear_oauth_token() -> Result<bool> {
    if let Ok(mut guard) = oauth_token_cache().lock() {
        guard.clear();
    }
    let removed_legacy = remove_legacy_token();
    let mut removed_keyring = false;
    if let Ok(entry) = Entry::new(KEYRING_SERVICE_NAME, KEYRING_USERNAME) {
        match entry.delete_credential() {
            Ok(()) => removed_keyring = true,
            Err(keyring::Error::NoEntry) => {}
            Err(e) => bail!("Keyring delete error: {e}"),
        }
    }
    Ok(removed_legacy || removed_keyring)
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

async fn get_oauth2_access_token(
    http: &Client,
    config_path: Option<&str>,
    force_refresh: bool,
) -> Result<String> {
    let cfg = load_client_config(config_path)?;

    if !force_refresh {
        if let Ok(guard) = oauth_token_cache().lock() {
            if let Some(cached) = guard.get(&cfg.client_id) {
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
            if let Some(cached) = guard.get(&cfg.client_id) {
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

    let mut creds = get_keyring_token().filter(|c| matches_client_config(config_path, &cfg, c));
    if creds.is_some() {
        if config_path.is_none() {
            remove_legacy_token();
        }
    } else if let Some(legacy) = legacy_token_path() {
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

    let final_creds = match creds {
        Some(c) if !force_refresh && is_oauth_token_fresh(&c) => c,
        Some(mut c) => match refresh_user_token(http, &mut c).await {
            Ok(()) => {
                needs_save = true;
                c
            }
            Err(TokenRefreshError::PermanentRejection(_)) => {
                needs_save = true;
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
            run_oauth_flow(http, &cfg).await?
        }
    };

    if let Ok(mut guard) = oauth_token_cache().lock() {
        guard.insert(cfg.client_id.clone(), final_creds.clone());
    }

    if needs_save {
        if let Err(e) = save_keyring_token(&final_creds) {
            eprintln!(
                "Warning: Could not save OAuth token to Windows Credential Manager ({e}). \
               Use --auth=adc if keyring is unavailable."
            );
        } else if config_path.is_none() || migrated_from_legacy {
            remove_legacy_token();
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

pub fn quota_project(provider: AuthProvider) -> Option<String> {
    ["COLAB_QUOTA_PROJECT", "GOOGLE_CLOUD_QUOTA_PROJECT"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find_map(nonempty_project)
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

pub async fn get_access_token(
    http: &Client,
    config_path: Option<&str>,
    provider: AuthProvider,
    force_refresh: bool,
) -> Result<String> {
    match provider {
        AuthProvider::Oauth2 => get_oauth2_access_token(http, config_path, force_refresh).await,
        AuthProvider::Adc => get_adc_access_token(http, force_refresh).await,
    }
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
}
