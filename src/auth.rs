use crate::state::{default_colab_dir, expand_tilde};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Duration, Utc};
use clap::ValueEnum;
use keyring::Entry;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::OnceLock;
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

fn get_keyring_token() -> Option<AuthorizedUserToken> {
    let entry = Entry::new(KEYRING_SERVICE_NAME, KEYRING_USERNAME).ok()?;
    let raw = entry.get_password().ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_keyring_token(tok: &AuthorizedUserToken) -> Result<()> {
    let entry = Entry::new(KEYRING_SERVICE_NAME, KEYRING_USERNAME)?;
    let json = serde_json::to_string(tok)?;
    entry.set_password(&json)?;
    Ok(())
}

pub fn clear_oauth_token() -> Result<bool> {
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

async fn refresh_user_token(
    http: &Client,
    creds: &mut AuthorizedUserToken,
) -> std::result::Result<(), TokenRefreshError> {
    let Some(refresh_token) = creds.refresh_token.as_deref().filter(|s| !s.is_empty()) else {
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
    if matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED) {
        let body = resp.text().await.unwrap_or_default();
        return Err(TokenRefreshError::PermanentRejection(format!(
            "Token refresh rejected ({status}): {}",
            body.chars().take(160).collect::<String>()
        )));
    }
    if !status.is_success() {
        return Err(TokenRefreshError::Transient(anyhow::anyhow!(
            "Token refresh temporary HTTP error ({status})"
        )));
    }

    let parsed: TokenExchangeResponse = resp
        .json()
        .await
        .map_err(|e| TokenRefreshError::Transient(e.into()))?;

    creds.token = Some(parsed.access_token);
    if let Some(rt) = parsed.refresh_token {
        creds.refresh_token = Some(rt);
    }
    if let Some(secs) = parsed.expires_in {
        creds.expiry = Some(Utc::now() + Duration::seconds(secs));
    }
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
               BufReader::new((&mut socket).take(8192)).read_line(&mut request).await
           }).await;
           if !matches!(read, Ok(Ok(_))) || !request.ends_with("\r\n") {
               continue;
           }

           let mut fields = request.split_whitespace();
           let (Some("GET"), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
               (fields.next(), fields.next(), fields.next(), fields.next())
           else {
               let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
               continue;
           };
           let callback = if target.starts_with("/?") { redirect.join(target).ok() } else { None };
           if let Some(callback) = callback {
               let mut states = callback.query_pairs().filter(|(key, _)| key == "state");
               if states.next().is_some_and(|(_, value)| value == state) && states.next().is_none() {
                   let mut codes = callback.query_pairs().filter(|(key, _)| key == "code");
                   let result = if let Some((_, error)) = callback.query_pairs().find(|(key, _)| key == "error") {
                       Err(anyhow::anyhow!("Google OAuth authorization failed: {error}"))
                   } else {
                       codes.next().filter(|(_, code)| !code.is_empty() && codes.next().is_none())
                           .map(|(_, code)| code.into_owned())
                           .context("OAuth callback did not contain exactly one authorization code")
                   };
                   let body = if result.is_ok() {
                       "Authorization response received. You can close this tab and return to Colab CLI."
                   } else {
                       "Authorization failed. Return to Colab CLI for details."
                   };
                   let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                   let _ = socket.write_all(response.as_bytes()).await;
                   return result;
               }
           }
           let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
       }
   }).await.context("Timed out waiting for Google sign-in")?
}

async fn run_oauth_flow(http: &Client, cfg: &InstalledClientConfig) -> Result<AuthorizedUserToken> {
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

    Ok(AuthorizedUserToken {
        token: Some(tok.access_token),
        refresh_token: tok.refresh_token,
        token_uri: cfg.token_uri.clone(),
        client_id: cfg.client_id.clone(),
        client_secret: cfg.client_secret.clone(),
        scopes: tok
            .scope
            .map(|s| s.split_whitespace().map(String::from).collect()),
        expiry: tok
            .expires_in
            .map(|secs| Utc::now() + Duration::seconds(secs)),
    })
}

fn matches_client_config(
    path: Option<&str>,
    cfg: &InstalledClientConfig,
    creds: &AuthorizedUserToken,
) -> bool {
    path.is_none() || creds.client_id == cfg.client_id
}

async fn get_oauth2_access_token(
    http: &Client,
    config_path: Option<&str>,
    force_refresh: bool,
) -> Result<String> {
    let cfg = load_client_config(config_path)?;
    let mut needs_save = false;

    let mut creds = get_keyring_token();
    if creds.is_some() {
        remove_legacy_token();
    } else if let Some(legacy) = legacy_token_path() {
        if legacy.exists() {
            if let Ok(raw) = fs::read_to_string(&legacy) {
                if let Ok(parsed) = serde_json::from_str::<AuthorizedUserToken>(&raw) {
                    creds = Some(parsed);
                    needs_save = true;
                }
            }
        }
    }

    let is_valid = |c: &AuthorizedUserToken| -> bool {
        if force_refresh {
            return false;
        }
        let Some(t) = &c.token else { return false };
        if t.is_empty() {
            return false;
        }
        match c.expiry {
            Some(exp) => exp > Utc::now() + Duration::seconds(60),
            None => false,
        }
    };

    let final_creds = match creds.filter(|c| matches_client_config(config_path, &cfg, c)) {
        Some(c) if is_valid(&c) => c,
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

    if needs_save {
        if let Err(e) = save_keyring_token(&final_creds) {
            eprintln!(
                "Warning: Could not save OAuth token to Windows Credential Manager ({e}). \
               Use --auth=adc if keyring is unavailable."
            );
        } else {
            remove_legacy_token();
        }
    }

    final_creds
        .token
        .context("Credentials contain no valid access token")
}

fn discover_windows_adc_file() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }
    // Windows gcloud location: %APPDATA%\gcloud\application_default_credentials.json
    if let Some(appdata) = dirs::config_dir() {
        let win_adc = appdata
            .join("gcloud")
            .join("application_default_credentials.json");
        if win_adc.exists() {
            return Some(win_adc);
        }
    }
    // Fallback Unix-style ~/.config/gcloud/...
    if let Some(home) = dirs::home_dir() {
        let unix_adc = home
            .join(".config")
            .join("gcloud")
            .join("application_default_credentials.json");
        if unix_adc.exists() {
            return Some(unix_adc);
        }
    }
    None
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
            let raw = fs::read_to_string(discover_windows_adc_file()?).ok()?;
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
    let Some(adc_path) = discover_windows_adc_file() else {
        bail!(
            "No valid default credentials found. To authenticate, run:\n\n\
           \x20 gcloud auth application-default login \\\n\
           \x20     --scopes=openid,https://www.googleapis.com/auth/cloud-platform,\
           https://www.googleapis.com/auth/userinfo.email,\
           https://www.googleapis.com/auth/colaboratory"
        );
    };

    if !force_refresh {
        let guard = adc_token_cache().lock().await;
        if let Some((tok, exp)) = guard.get(&adc_path) {
            if !tok.is_empty() && *exp > Utc::now() + Duration::seconds(60) {
                return Ok(tok.clone());
            }
        }
    }

    let raw = fs::read_to_string(&adc_path)?;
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
    adc_token_cache()
        .lock()
        .await
        .insert(adc_path, (tok.clone(), exp));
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
    }
}
