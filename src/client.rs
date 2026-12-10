use crate::state::{SessionState, SettingsStore};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::{DateTime, Duration, Utc};
use reqwest::{header, Client, Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::Duration as StdDuration;
use url::Url;
use uuid::Uuid;

pub const COLAB_DOMAIN: &str = "https://colab.research.google.com";
pub const COLAB_PUBLIC_API: &str = "https://colaboratory.googleapis.com";
pub const COLAB_CLIENT_AGENT: &str = "colab-cli";
const XSSI_PREFIX: &str = ")]}'\n";

pub fn uuid_to_web_safe_base64(id: Uuid) -> String {
    let s = id.to_string();
    let transformed = s.replace('-', "_");
    let padding = ".".repeat(44usize.saturating_sub(s.len()));
    format!("{transformed}{padding}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Accelerator {
    NONE,
    G4,
    T4,
    L4,
    A100,
    H100,
    V5E1,
    V6E1,
}

impl Accelerator {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NONE => "NONE",
            Self::G4 => "G4",
            Self::T4 => "T4",
            Self::L4 => "L4",
            Self::A100 => "A100",
            Self::H100 => "H100",
            Self::V5E1 => "V5E1",
            Self::V6E1 => "V6E1",
        }
    }

    pub fn supports_high_mem(&self) -> bool {
        matches!(self, Self::NONE | Self::T4 | Self::A100)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Default,
    Gpu,
    Tpu,
}

impl Variant {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "DEFAULT",
            Self::Gpu => "GPU",
            Self::Tpu => "TPU",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Standard = 0,
    HighRam = 1,
}

impl Shape {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Standard => "STANDARD",
            Self::HighRam => "HIGH_RAM",
        }
    }

    pub fn from_int(v: i64) -> Self {
        if v == 1 {
            Self::HighRam
        } else {
            Self::Standard
        }
    }
}

pub fn shape_display_label(shape: &str) -> &'static str {
    if shape == "HIGH_RAM" || shape == "1" {
        "High-RAM"
    } else {
        "Standard"
    }
}

pub fn hardware_label(acc: &str) -> &str {
    if acc == "NONE" {
        "CPU"
    } else {
        acc
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeProxyInfo {
    pub token: String,
    #[serde(alias = "tokenExpiresInSeconds")]
    pub token_expires_in_seconds: i64,
    pub url: String,
}

impl RuntimeProxyInfo {
    pub fn expires_at(&self) -> DateTime<Utc> {
        Utc::now() + Duration::seconds(self.token_expires_in_seconds)
    }
}

#[derive(Debug, Clone)]
pub struct ListedAssignment {
    pub accelerator: String,
    pub endpoint: String,
    pub variant_name: String,
    pub machine_shape_name: String,
    pub runtime_proxy_info: RuntimeProxyInfo,
}

#[derive(Debug, Deserialize)]
pub struct CcuInfo {
    #[serde(alias = "currentBalance")]
    pub current_balance: f64,
    #[serde(alias = "consumptionRateHourly")]
    pub consumption_rate_hourly: f64,
    #[serde(alias = "assignmentsCount")]
    pub assignments_count: i64,
}

pub fn format_consumption_status(ccu: &CcuInfo) -> String {
    format!(
        "Current balance: {:.2} compute units\nUsage rate: {:.2}/hr\nActive assignments: {}",
        ccu.current_balance, ccu.consumption_rate_hourly, ccu.assignments_count
    )
}

#[derive(Debug)]
pub struct HttpStatusError {
    pub status: Option<StatusCode>,
    pub message: String,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for HttpStatusError {}

pub struct ColabClient {
    pub http: Client,
    pub access_token: String,
    pub use_public_api: bool,
    quota_project: Option<String>,
}

impl ColabClient {
    pub fn new(
        http: Client,
        access_token: String,
        use_public_api: bool,
        quota_project: Option<String>,
    ) -> Self {
        Self {
            http,
            access_token,
            use_public_api,
            quota_project,
        }
    }

    pub fn strip_xssi(raw: &str) -> &str {
        raw.strip_prefix(XSSI_PREFIX)
            .or_else(|| raw.strip_prefix(")]}'"))
            .unwrap_or(raw)
            .trim_start()
    }

    async fn issue_raw(
        &self,
        method: Method,
        mut url: Url,
        extra_headers: Option<Vec<(&str, &str)>>,
        settings_store: Option<&SettingsStore>,
    ) -> std::result::Result<String, HttpStatusError> {
        if url.host_str() == Some("colab.research.google.com") {
            let has_authuser = url.query_pairs().any(|(k, _)| k == "authuser");
            if !has_authuser {
                url.query_pairs_mut().append_pair("authuser", "0");
            }
        }

        let timeout_secs = std::env::var("COLAB_CLI_REQUEST_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(120);

        let mut req = self
            .http
            .request(method.clone(), url.clone())
            .bearer_auth(&self.access_token)
            .header(header::ACCEPT, "application/json")
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
            .timeout(StdDuration::from_secs(timeout_secs));

        let is_public_api =
            url.scheme() == "https" && url.host_str() == Some("colaboratory.googleapis.com");
        if is_public_api {
            if let Some(project) = &self.quota_project {
                req = req.header("x-goog-user-project", project);
            }
        }

        if let Some(hdrs) = extra_headers {
            for (k, v) in hdrs {
                req = req.header(k, v);
            }
        }

        // Prevent HTTP 411 Length Required on Google Frontends
        if method == Method::POST {
            req = req.body("{}");
        }

        let resp = req.send().await.map_err(|e| HttpStatusError {
            status: e.status(),
            message: format!("Network error on {method} {url}: {e}"),
        })?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            let mut hint = String::new();
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                if let Some(store) = settings_store {
                    let mut s = store.load();
                    if url.host_str() == Some("colaboratory.googleapis.com") {
                        s.public_api_supported = Some(false);
                        let _ = store.save(&s);
                        if s.tunnel_api_supported == Some(true) {
                            hint = " (Public API access denied; pass --no-public-api)".to_string();
                        }
                    } else if url.host_str() == Some("colab.research.google.com") {
                        s.tunnel_api_supported = Some(false);
                        let _ = store.save(&s);
                        if s.public_api_supported == Some(true) {
                            hint = " (Tunnel API access denied; pass --public-api)".to_string();
                        }
                    }
                }
            }
            if is_public_api && status == StatusCode::FORBIDDEN {
                hint.push_str(" Check Public API access and API enablement on your quota project, and verify serviceusage.services.use. Set COLAB_QUOTA_PROJECT if applicable, or try --no-public-api.");
            }
            return Err(HttpStatusError {
                status: Some(status),
                message: format!("Failed {method} {url}: {status}{hint}"),
            });
        }

        Ok(Self::strip_xssi(&text).to_string())
    }

    async fn issue_json<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        extra_headers: Option<Vec<(&str, &str)>>,
        settings_store: Option<&SettingsStore>,
    ) -> std::result::Result<T, HttpStatusError> {
        let body = self
            .issue_raw(method, url, extra_headers, settings_store)
            .await?;
        serde_json::from_str(&body).map_err(|e| HttpStatusError {
            status: None,
            message: format!(
                "JSON decode error: {e} (body: {})",
                &body[..body.len().min(200)]
            ),
        })
    }

    pub async fn get_ccu_info(&self) -> Result<CcuInfo> {
        let url = Url::parse(&format!("{COLAB_DOMAIN}/tun/m/ccu-info"))?;
        Ok(self.issue_json(Method::GET, url, None, None).await?)
    }

    pub async fn check_api_access(&self, settings_store: &SettingsStore) -> (bool, bool) {
        let pub_ok = self.list_assignments_public(None).await.is_ok();
        let tun_ok = self.list_assignments_tunnel(None).await.is_ok();
        let mut s = settings_store.load();
        s.public_api_supported = Some(pub_ok);
        s.tunnel_api_supported = Some(tun_ok);
        let _ = settings_store.save(&s);
        (pub_ok, tun_ok)
    }

    pub async fn list_assignments(
        &self,
        settings_store: Option<&SettingsStore>,
    ) -> Result<Vec<ListedAssignment>> {
        if self.use_public_api {
            self.list_assignments_public(settings_store).await
        } else {
            self.list_assignments_tunnel(settings_store).await
        }
    }

    async fn list_assignments_tunnel(
        &self,
        settings_store: Option<&SettingsStore>,
    ) -> Result<Vec<ListedAssignment>> {
        let url = Url::parse(&format!("{COLAB_DOMAIN}/tun/m/assignments"))?;
        let val: Value = self
            .issue_json(Method::GET, url, None, settings_store)
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("assignments").and_then(|v| v.as_array()) {
            for item in arr {
                let acc = item
                    .get("accelerator")
                    .and_then(|v| v.as_str())
                    .unwrap_or("NONE")
                    .to_string();
                let endpoint = item
                    .get("endpoint")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let variant_int = item.get("variant").and_then(|v| v.as_i64()).unwrap_or(0);
                let variant_name = match variant_int {
                    1 => "GPU",
                    2 => "TPU",
                    _ => "DEFAULT",
                }
                .to_string();
                let shape_int = item
                    .get("machineShape")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let shape_name = Shape::from_int(shape_int).name().to_string();
                if let Some(rpi_val) = item.get("runtimeProxyInfo") {
                    if let Ok(rpi) = serde_json::from_value::<RuntimeProxyInfo>(rpi_val.clone()) {
                        out.push(ListedAssignment {
                            accelerator: acc,
                            endpoint,
                            variant_name,
                            machine_shape_name: shape_name,
                            runtime_proxy_info: rpi,
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    async fn list_assignments_public(
        &self,
        settings_store: Option<&SettingsStore>,
    ) -> Result<Vec<ListedAssignment>> {
        let url = Url::parse(&format!("{COLAB_PUBLIC_API}/v1beta/runtimes"))?;
        let val: Value = self
            .issue_json(Method::GET, url, None, settings_store)
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("runtimes").and_then(|v| v.as_array()) {
            for r in arr {
                let spec = &r["runtimeSpec"];
                let conn = &r["connectionInfo"];
                let shape_name = if spec["shape"].as_str() == Some("SHAPE_HIGHMEM") {
                    "HIGH_RAM"
                } else {
                    "STANDARD"
                }
                .to_string();
                let variant_name = match spec["variant"].as_str() {
                    Some("VARIANT_GPU") => "GPU",
                    Some("VARIANT_TPU") => "TPU",
                    _ => "DEFAULT",
                }
                .to_string();
                let accelerator = spec["accelerator"].as_str().unwrap_or("NONE").to_string();
                let name = r["name"].as_str().unwrap_or("");
                let endpoint = conn["endpoint"]
                    .as_str()
                    .unwrap_or_else(|| name.strip_prefix("runtimes/").unwrap_or(name))
                    .to_string();

                let expires_in = conn["expireTime"]
                    .as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| (dt.with_timezone(&Utc) - Utc::now()).num_seconds().max(0))
                    .unwrap_or(3600);

                out.push(ListedAssignment {
                    accelerator,
                    endpoint,
                    variant_name,
                    machine_shape_name: shape_name,
                    runtime_proxy_info: RuntimeProxyInfo {
                        token: conn["token"].as_str().unwrap_or_default().to_string(),
                        token_expires_in_seconds: expires_in,
                        url: conn["url"].as_str().unwrap_or_default().to_string(),
                    },
                });
            }
        }
        Ok(out)
    }

    pub async fn unassign(&self, endpoint: &str) -> Result<()> {
        let url = Url::parse(&format!("{COLAB_DOMAIN}/tun/m/unassign/{endpoint}"))?;
        let get_val: Value = self
            .issue_json(Method::GET, url.clone(), None, None)
            .await?;
        let xsrf = get_val["token"]
            .as_str()
            .context("Missing XSRF token from GET /unassign")?;
        let _ = self
            .issue_raw(
                Method::POST,
                url,
                Some(vec![("X-Goog-Colab-Token", xsrf)]),
                None,
            )
            .await?;
        Ok(())
    }

    fn build_assign_url(
        nbh: Uuid,
        variant: Variant,
        accelerator: Accelerator,
        shape: Shape,
    ) -> Result<Url> {
        let mut url = Url::parse(&format!("{COLAB_DOMAIN}/tun/m/assign"))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("nbh", &uuid_to_web_safe_base64(nbh));
            if variant != Variant::Default {
                qp.append_pair("variant", variant.as_str());
            }
            if accelerator != Accelerator::NONE {
                qp.append_pair("accelerator", accelerator.as_str());
            }
            if shape == Shape::HighRam {
                qp.append_pair("shape", "hm");
            }
        }
        Ok(url)
    }

    pub async fn assign(
        &self,
        variant: Variant,
        accelerator: Accelerator,
        shape: Shape,
    ) -> std::result::Result<(String, RuntimeProxyInfo), HttpStatusError> {
        let nbh = Uuid::new_v4();
        let url = Self::build_assign_url(nbh, variant, accelerator, shape).unwrap();

        let first: Value = self
            .issue_json(Method::GET, url.clone(), None, None)
            .await?;
        if let (Some(ep), Some(rpi)) = (
            first.get("endpoint").and_then(|v| v.as_str()),
            first.get("runtimeProxyInfo"),
        ) {
            if let Ok(parsed_rpi) = serde_json::from_value::<RuntimeProxyInfo>(rpi.clone()) {
                return Ok((ep.to_string(), parsed_rpi));
            }
        }

        let mut xsrf_token = first["token"].as_str().unwrap_or_default().to_string();
        let retries: u32 = std::env::var("COLAB_CLI_ASSIGN_RETRIES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let backoff_base: f64 = std::env::var("COLAB_CLI_RETRY_BACKOFF")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10.0);

        for attempt in 0..=retries {
            match self
                .issue_json::<Value>(
                    Method::POST,
                    url.clone(),
                    Some(vec![("X-Goog-Colab-Token", xsrf_token.as_str())]),
                    None,
                )
                .await
            {
                Ok(post_val) => {
                    let ep = post_val["endpoint"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let rpi: RuntimeProxyInfo = serde_json::from_value(
                        post_val["runtimeProxyInfo"].clone(),
                    )
                    .map_err(|e| HttpStatusError {
                        status: None,
                        message: format!("Malformed PostAssignmentResponse: {e}"),
                    })?;
                    return Ok((ep, rpi));
                }
                Err(err) => {
                    let retryable = match err.status {
                        Some(StatusCode::BAD_GATEWAY)
                        | Some(StatusCode::SERVICE_UNAVAILABLE)
                        | Some(StatusCode::GATEWAY_TIMEOUT)
                        | None => true,
                        _ => false,
                    };
                    if !retryable || attempt >= retries {
                        return Err(err);
                    }
                    let delay = backoff_base * 2f64.powi(attempt as i32);
                    tokio::time::sleep(StdDuration::from_secs_f64(delay)).await;

                    // Reconcile uncertain POST via GET before retrying
                    let check: Value = self
                        .issue_json(Method::GET, url.clone(), None, None)
                        .await?;
                    if let (Some(ep), Some(rpi)) = (
                        check.get("endpoint").and_then(|v| v.as_str()),
                        check.get("runtimeProxyInfo"),
                    ) {
                        if let Ok(parsed_rpi) =
                            serde_json::from_value::<RuntimeProxyInfo>(rpi.clone())
                        {
                            return Ok((ep.to_string(), parsed_rpi));
                        }
                    }
                    if let Some(tok) = check.get("token").and_then(|v| v.as_str()) {
                        xsrf_token = tok.to_string();
                    }
                }
            }
        }

        Err(HttpStatusError {
            status: None,
            message: "Assignment retries exhausted".to_string(),
        })
    }

    /// DriveFS ephemeral credentials propagation (`commands/automation.py`)
    pub async fn propagate_drive_credentials(&self, endpoint: &str) -> Result<()> {
        let base_url = format!("{COLAB_DOMAIN}/tun/m/credentials-propagation/{endpoint}");
        let params_dry = [
            ("authuser", "0"),
            ("authtype", "dfs_ephemeral"),
            ("version", "2"),
            ("dryrun", "true"),
            ("propagate", "true"),
            ("record", "false"),
        ];

        eprintln!("\n[colab] Intercepted Drive Auth Request. Connecting to {COLAB_DOMAIN}...");
        let get_text = self
            .http
            .get(&base_url)
            .bearer_auth(&self.access_token)
            .query(&params_dry)
            .send()
            .await?
            .text()
            .await?;

        let get_json: Value = serde_json::from_str(Self::strip_xssi(&get_text)).unwrap_or_default();
        let Some(xsrf) = get_json.get("token").and_then(|v| v.as_str()) else {
            bail!("[colab] Drive credentials could not be propagated (missing token).");
        };

        let form = reqwest::multipart::Form::new().text("file_id", "empty.ipynb");
        let dry_resp = self
            .http
            .post(&base_url)
            .bearer_auth(&self.access_token)
            .query(&params_dry)
            .header("x-goog-colab-token", xsrf)
            .multipart(form)
            .send()
            .await?
            .text()
            .await?;

        let dry_json: Value = serde_json::from_str(Self::strip_xssi(&dry_resp)).unwrap_or_default();

        if dry_json.get("success").and_then(|v| v.as_bool()) != Some(true) {
            if let Some(uri) = dry_json
                .get("unauthorized_redirect_uri")
                .and_then(|v| v.as_str())
            {
                eprintln!("\n[colab] REQUIRED: Google Drive Authorization needed.\nPlease visit:\n\n{uri}\n");
                let _ = open::that(uri);
                eprint!("Press Enter after you have granted access... ");
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line)? == 0 {
                    bail!(
                        "Drive authorization requires browser consent and confirmation on stdin."
                    );
                }
            } else {
                bail!(
                   "[colab] Drive credentials could not be propagated. Ensure your browser approves using the same Google account as `colab whoami`."
               );
            }
        }

        eprintln!("[colab] Authorizing VM...");
        let params_real = [
            ("authuser", "0"),
            ("authtype", "dfs_ephemeral"),
            ("version", "2"),
            ("dryrun", "false"),
            ("propagate", "true"),
            ("record", "false"),
        ];
        let form2 = reqwest::multipart::Form::new().text("file_id", "empty.ipynb");
        let final_resp = self
            .http
            .post(&base_url)
            .bearer_auth(&self.access_token)
            .query(&params_real)
            .header("x-goog-colab-token", xsrf)
            .multipart(form2)
            .send()
            .await?;

        if !final_resp.status().is_success() {
            bail!(
                "Drive credential propagation failed (HTTP {}). Use the Google account shown by `colab whoami` in a matching browser profile, then retry.",
                final_resp.status()
            );
        }
        ensure_drive_propagation_success(&final_resp.text().await?)?;
        eprintln!("[colab] Credentials propagated. Resuming mount...");
        Ok(())
    }
}

fn ensure_drive_propagation_success(body: &str) -> Result<()> {
    let result: Value = serde_json::from_str(ColabClient::strip_xssi(body))
        .context("Invalid Drive credential propagation response")?;
    anyhow::ensure!(result["success"].as_bool() == Some(true),
        "Drive credential propagation was not confirmed. Complete browser consent using the Google account shown by `colab whoami` and retry.");
    Ok(())
}

#[test]
fn drive_propagation_requires_explicit_success() {
    assert!(ensure_drive_propagation_success(")]}'\n{\"success\":true}").is_ok());
    for body in [r#"{"success":false}"#, "{}", "not JSON"] {
        assert!(ensure_drive_propagation_success(body).is_err());
    }
}

/// Jupyter Contents REST client (`contents.py`)
pub struct ContentsClient {
    http: Client,
    base_url: String,
    token: String,
}

impl ContentsClient {
    pub fn new(http: Client, session: &SessionState) -> Self {
        Self {
            http,
            base_url: session.url.trim_end_matches('/').to_string(),
            token: session.token.clone(),
        }
    }

    fn build_url(&self, remote_path: &str, with_content: Option<&str>) -> Result<Url> {
        let clean = remote_path
            .trim_matches('/')
            .split('/')
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let mut url = Url::parse(&format!("{}/api/contents/{}", self.base_url, clean))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("authuser", "0");
            qp.append_pair("colab-runtime-proxy-token", &self.token);
            if let Some(c) = with_content {
                qp.append_pair("content", c);
            }
        }
        Ok(url)
    }

    pub async fn list_dir(&self, remote_path: &str) -> Result<Value> {
        let url = self.build_url(remote_path, None)?;
        let resp = self.http.get(url).send().await?;
        if resp.status() == StatusCode::NOT_FOUND {
            bail!("File or directory not found: {remote_path}");
        }
        Ok(resp.error_for_status()?.json().await?)
    }

    pub async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<()> {
        let bytes = fs::read(local_path)?;
        let b64 = B64.encode(&bytes);
        let filename = remote_path.rsplit('/').next().unwrap_or(remote_path);
        let payload = serde_json::json!({
            "name": filename,
            "path": remote_path,
            "type": "file",
            "format": "base64",
            "content": b64,
            "chunk": 1,
        });
        let url = self.build_url(remote_path, None)?;
        self.http
            .put(url)
            .json(&payload)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    pub async fn download(&self, remote_path: &str, local_path: &Path) -> Result<()> {
        let url = self.build_url(remote_path, Some("1"))?;
        let resp = self.http.get(url).send().await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Err(HttpStatusError {
                status: Some(StatusCode::NOT_FOUND),
                message: format!("File or directory not found: {remote_path}"),
            }
            .into());
        }
        let data: Value = resp.error_for_status()?.json().await?;
        if data["type"].as_str() == Some("directory") {
            bail!("Cannot download a directory: {remote_path}");
        }

        let fmt = data["format"].as_str().unwrap_or("");
        let out_bytes = match fmt {
            "base64" => decode_contents_base64(
                data["content"]
                    .as_str()
                    .context("Missing base64 file content")?,
            )?,
            "json" => serde_json::to_vec_pretty(&data["content"])?,
            _ => data["content"].as_str().unwrap_or("").as_bytes().to_vec(),
        };
        fs::write(local_path, out_bytes)?;
        Ok(())
    }

    pub async fn rm(&self, remote_path: &str) -> Result<()> {
        let url = self.build_url(remote_path, None)?;
        let resp = self.http.delete(url).send().await?;
        if resp.status() == StatusCode::NOT_FOUND {
            bail!("File or directory not found: {remote_path}");
        }
        resp.error_for_status()?;
        Ok(())
    }
}

// Jupyter's Contents API can wrap base64 lines in ASCII whitespace.
fn decode_contents_base64(encoded: &str) -> Result<Vec<u8>> {
    let compact: Vec<u8> = encoded
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    B64.decode(compact).context("Invalid base64 file content")
}

#[cfg(test)]
mod contents_tests {
    use super::decode_contents_base64;

    #[test]
    fn accepts_wrapped_binary_content() {
        assert_eq!(
            decode_contents_base64(" \tAAEC\r\n/f7/\n").unwrap(),
            [0, 1, 2, 253, 254, 255]
        );
        assert!(decode_contents_base64("").unwrap().is_empty());
        assert!(decode_contents_base64("AA!C").is_err());
    }
}
