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
use std::time::{Duration as StdDuration, Instant};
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

#[allow(clippy::upper_case_acronyms)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocationTarget {
    pub variant: Variant,
    pub accelerator: Accelerator,
    pub shape: Shape,
}

pub fn parse_gpu_chain(raw: &str) -> Result<Vec<Accelerator>, String> {
    parse_chain(
        raw,
        |item| match item {
            "T4" => Some(Accelerator::T4),
            "L4" => Some(Accelerator::L4),
            "G4" => Some(Accelerator::G4),
            "A100" => Some(Accelerator::A100),
            "H100" => Some(Accelerator::H100),
            _ => None,
        },
        "T4, L4, G4, A100, H100",
    )
}

pub fn parse_tpu_chain(raw: &str) -> Result<Vec<Accelerator>, String> {
    parse_chain(
        raw,
        |item| match item {
            "V5E1" | "V5E" | "V5E-1" => Some(Accelerator::V5E1),
            "V6E1" | "V6E" | "V6E-1" => Some(Accelerator::V6E1),
            _ => None,
        },
        "V5E1, V6E1",
    )
}

fn parse_chain(
    raw: &str,
    parse: impl Fn(&str) -> Option<Accelerator>,
    supported: &str,
) -> Result<Vec<Accelerator>, String> {
    raw.split(',')
        .map(|item| {
            parse(&item.trim().to_ascii_uppercase()).ok_or_else(|| {
                format!(
                    "Unsupported accelerator {item:?}; choose from {supported} in fallback order"
                )
            })
        })
        .collect()
}

impl AllocationTarget {
    pub fn new(variant: Variant, accelerator: Accelerator, high_mem: bool) -> Self {
        let shape = if high_mem && accelerator.supports_high_mem() {
            Shape::HighRam
        } else {
            Shape::Standard
        };
        Self {
            variant,
            accelerator,
            shape,
        }
    }
}

#[derive(Clone, Copy)]
pub struct AssignPolicy {
    pub retries: u32,
    pub wait: StdDuration,
}

#[derive(Debug)]
enum AttemptError {
    Transient(String),
    Rejected(String),
    Fatal(anyhow::Error),
}

impl From<HttpStatusError> for AttemptError {
    fn from(err: HttpStatusError) -> Self {
        match err.status {
            Some(status) if matches!(status.as_u16(), 429 | 502..=504) => {
                Self::Transient(format!("HTTP {}", status.as_u16()))
            }
            Some(status) if matches!(status.as_u16(), 400 | 403 | 412) => Self::Rejected(format!(
                "HTTP {} (request rejected; check account access or quota)",
                status.as_u16()
            )),
            _ if err.transient_transport => {
                Self::Transient("connection interrupted or timed out".into())
            }
            _ => Self::Fatal(err.into()),
        }
    }
}

async fn allocate<T, F>(
    targets: &[AllocationTarget],
    policy: AssignPolicy,
    mut attempt: impl FnMut(usize, StdDuration) -> F,
) -> Result<(T, AllocationTarget)>
where
    F: std::future::Future<Output = Result<T, AttemptError>>,
{
    let started = Instant::now();
    let waiting = !policy.wait.is_zero();
    let mut eligible = vec![true; targets.len()];
    let mut failures = vec![String::new(); targets.len()];
    let attempts = if waiting && targets.len() > 1 {
        1
    } else {
        u64::from(policy.retries) + 1
    };
    let backoff = std::env::var("COLAB_CLI_RETRY_BACKOFF")
        .ok()
        .and_then(|value| value.parse().ok())
        .and_then(|secs| StdDuration::try_from_secs_f64(secs).ok())
        .unwrap_or(StdDuration::from_secs(5));

    loop {
        for (idx, target) in targets.iter().enumerate() {
            if !eligible[idx] {
                continue;
            }
            let label = hardware_label(target.accelerator.as_str());
            let attempt_timeout = match target.variant {
                Variant::Tpu => StdDuration::from_secs(120),
                _ => StdDuration::from_secs(45),
            };
            for step in 0..attempts {
                let remaining = policy.wait.saturating_sub(started.elapsed());
                if waiting && remaining.is_zero() {
                    bail!("Allocation wait expired: {}", failures.join("; "));
                }
                let budget = if waiting {
                    remaining.min(attempt_timeout)
                } else {
                    attempt_timeout
                };
                let countdown = if waiting {
                    format!(", {:.1}s left", remaining.as_secs_f64())
                } else {
                    String::new()
                };
                eprintln!("[colab] Trying {label} ({}, attempt {}/{attempts}, up to {:.1}s{countdown})...",
                    shape_display_label(target.shape.name()), step + 1, budget.as_secs_f64());
                match attempt(idx, budget).await {
                    Ok(value) => {
                        eprintln!("[colab] Allocated {label}.");
                        return Ok((value, *target));
                    }
                    Err(AttemptError::Fatal(err)) => {
                        return Err(err.context(format!("Allocation failed for {label}")))
                    }
                    Err(AttemptError::Rejected(reason)) => {
                        eprintln!("[colab] {label}: {reason}");
                        failures[idx] = format!("{label}: {reason}");
                        eligible[idx] = false;
                        break;
                    }
                    Err(AttemptError::Transient(reason)) => {
                        eprintln!("[colab] {label}: {reason}");
                        failures[idx] = format!("{label}: {reason}");
                    }
                }
                if step + 1 < attempts {
                    let delay = backoff
                        .min(StdDuration::from_secs(30))
                        .saturating_mul(1 << step.min(3))
                        .min(StdDuration::from_secs(30));
                    let delay = if waiting {
                        delay.min(policy.wait.saturating_sub(started.elapsed()))
                    } else {
                        delay
                    };
                    eprintln!("[colab] Retrying {label} in {:.1}s...", delay.as_secs_f64());
                    tokio::time::sleep(delay).await;
                }
            }
        }
        let remaining = policy.wait.saturating_sub(started.elapsed());
        if !waiting || !eligible.contains(&true) || remaining.is_zero() {
            bail!("Unable to allocate a runtime: {}", failures.join("; "));
        }
        let delay = remaining.min(StdDuration::from_secs(20));
        eprintln!(
            "[colab] Pools unavailable. Next poll in {:.1}s ({:.1}s left).",
            delay.as_secs_f64(),
            remaining.as_secs_f64()
        );
        tokio::time::sleep(delay).await;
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

#[allow(dead_code)]
pub fn format_consumption_status(ccu: &CcuInfo) -> String {
    format!(
        "Current balance: {:.2} compute units\nUsage rate: {:.2}/hr\nActive assignments: {}",
        ccu.current_balance, ccu.consumption_rate_hourly, ccu.assignments_count
    )
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageReport {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumption_rate_hourly: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignments_count: Option<i64>,
}

pub fn format_usage_report(report: &UsageReport) -> String {
    let mut lines = Vec::new();
    if let Some(ref tier) = report.tier {
        lines.push(format!("Subscription tier: {tier}"));
    }
    if let Some(bal) = report.current_balance {
        lines.push(format!("Current balance: {bal:.2} compute units"));
    }
    if let Some(rate) = report.consumption_rate_hourly {
        lines.push(format!("Usage rate: {rate:.2}/hr"));
    }
    if let Some(cnt) = report.assignments_count {
        lines.push(format!("Active assignments: {cnt}"));
    }
    if lines.is_empty() {
        format!(
            "Usage source: {} (no balance fields reported)",
            report.source
        )
    } else {
        lines.join("\n")
    }
}

pub fn parse_public_subscription_usage(
    val: &Value,
    fallback_assignments: Option<usize>,
) -> UsageReport {
    let tier = val
        .get("tier")
        .or_else(|| val.get("subscriptionTier"))
        .or_else(|| val.get("plan"))
        .and_then(|v| v.as_str())
        .map(|s| {
            s.trim_start_matches("TIER_")
                .trim_start_matches("SUBSCRIPTION_TIER_")
                .to_string()
        })
        .filter(|s| !s.is_empty());

    let num_field = |keys: &[&str]| -> Option<f64> {
        for k in keys {
            if let Some(v) = val.get(*k) {
                if let Some(f) = v.as_f64() {
                    return Some(f);
                }
                if let Some(s) = v.as_str().and_then(|s| s.parse::<f64>().ok()) {
                    return Some(s);
                }
            }
        }
        None
    };

    let current_balance = num_field(&[
        "computeUnitsBalance",
        "currentBalance",
        "current_balance",
        "paidComputeUnitsBalance",
        "balance",
    ]);
    let consumption_rate_hourly = num_field(&[
        "consumptionRateHourly",
        "consumption_rate_hourly",
        "burnRateHourly",
    ]);
    let assignments_count = val
        .get("assignmentsCount")
        .or_else(|| val.get("assignments_count"))
        .or_else(|| val.get("activeRuntimesCount"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse::<i64>().ok()))
        .or_else(|| fallback_assignments.map(|n| n as i64));

    UsageReport {
        source: "public_api".to_string(),
        tier,
        current_balance,
        consumption_rate_hourly,
        assignments_count,
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RuntimeSpecEntry {
    pub variant: String,
    pub accelerator: String,
    pub shapes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSpecsReport {
    pub source: String,
    pub specs: Vec<RuntimeSpecEntry>,
}

pub fn builtin_runtime_specs() -> Vec<RuntimeSpecEntry> {
    let mut out = Vec::new();
    for (variant, acc) in [
        (Variant::Default, Accelerator::NONE),
        (Variant::Gpu, Accelerator::T4),
        (Variant::Gpu, Accelerator::L4),
        (Variant::Gpu, Accelerator::G4),
        (Variant::Gpu, Accelerator::A100),
        (Variant::Gpu, Accelerator::H100),
        (Variant::Tpu, Accelerator::V5E1),
        (Variant::Tpu, Accelerator::V6E1),
    ] {
        let mut shapes = vec!["STANDARD".to_string()];
        if acc.supports_high_mem() {
            shapes.push("HIGH_RAM".to_string());
        }
        out.push(RuntimeSpecEntry {
            variant: variant.as_str().to_string(),
            accelerator: acc.as_str().to_string(),
            shapes,
        });
    }
    out
}

pub fn parse_public_runtime_specs_json(val: &Value) -> Vec<RuntimeSpecEntry> {
    let arr_opt = val
        .get("runtimeSpecs")
        .or_else(|| val.get("specs"))
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array());
    let Some(arr) = arr_opt else {
        return Vec::new();
    };
    let mut grouped: Vec<RuntimeSpecEntry> = Vec::new();
    for item in arr {
        let raw_var = item
            .get("variant")
            .and_then(|v| v.as_str())
            .unwrap_or("VARIANT_DEFAULT");
        let variant = match raw_var {
            "VARIANT_GPU" | "GPU" => "GPU",
            "VARIANT_TPU" | "TPU" => "TPU",
            _ => "DEFAULT",
        }
        .to_string();
        let accelerator = item
            .get("accelerator")
            .and_then(|v| v.as_str())
            .map(|s| s.trim_start_matches("ACCELERATOR_"))
            .filter(|s| !s.is_empty())
            .unwrap_or("NONE")
            .to_ascii_uppercase();

        let mut item_shapes = Vec::new();
        if let Some(sh_arr) = item
            .get("shapes")
            .or_else(|| item.get("supportedShapes"))
            .and_then(|v| v.as_array())
        {
            for sh in sh_arr {
                if let Some(s) = sh.as_str() {
                    let norm = if s.contains("HIGH") || s.eq_ignore_ascii_case("hm") {
                        "HIGH_RAM"
                    } else {
                        "STANDARD"
                    };
                    if !item_shapes.contains(&norm.to_string()) {
                        item_shapes.push(norm.to_string());
                    }
                }
            }
        } else if let Some(sh) = item
            .get("shape")
            .or_else(|| item.get("machineShape"))
            .and_then(|v| v.as_str())
        {
            let norm = if sh.contains("HIGH") || sh.eq_ignore_ascii_case("hm") {
                "HIGH_RAM"
            } else {
                "STANDARD"
            };
            item_shapes.push(norm.to_string());
        }
        if item_shapes.is_empty() {
            item_shapes.push("STANDARD".to_string());
        }

        if let Some(existing) = grouped
            .iter_mut()
            .find(|e| e.variant == variant && e.accelerator == accelerator)
        {
            for sh in item_shapes {
                if !existing.shapes.contains(&sh) {
                    existing.shapes.push(sh);
                }
            }
        } else {
            grouped.push(RuntimeSpecEntry {
                variant,
                accelerator,
                shapes: item_shapes,
            });
        }
    }
    grouped
}

#[derive(Debug)]
pub struct HttpStatusError {
    pub status: Option<StatusCode>,
    pub message: String,
    transient_transport: bool,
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
        url: Url,
        extra_headers: Option<Vec<(&str, &str)>>,
        settings_store: Option<&SettingsStore>,
    ) -> std::result::Result<String, HttpStatusError> {
        self.issue_raw_with_body(method, url, extra_headers, None, settings_store)
            .await
    }

    async fn issue_raw_with_body(
        &self,
        method: Method,
        mut url: Url,
        extra_headers: Option<Vec<(&str, &str)>>,
        json_body: Option<&Value>,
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
        if let Some(body_val) = json_body {
            req = req.json(body_val);
        } else if method == Method::POST {
            req = req.body("{}");
        }

        let transport_error = |err: reqwest::Error| HttpStatusError {
            status: err.status(),
            transient_transport: err.is_timeout()
                || err.is_connect()
                || err.is_body()
                || (err.is_request() && !err.is_builder()),
            message: format!(
                "Network error on {method} {}: {}",
                url.path(),
                err.without_url()
            ),
        };
        let resp = req.send().await.map_err(transport_error)?;
        let status = resp.status();

        if !status.is_success() {
            let mut hint = String::new();
            if status == StatusCode::FORBIDDEN {
                if let Some(store) = settings_store {
                    let s = store
                        .update(|st| {
                            if url.host_str() == Some("colaboratory.googleapis.com") {
                                st.public_api_supported = Some(false);
                            } else if url.host_str() == Some("colab.research.google.com") {
                                st.tunnel_api_supported = Some(false);
                            }
                            Ok(())
                        })
                        .unwrap_or_else(|_| store.load());
                    if url.host_str() == Some("colaboratory.googleapis.com")
                        && s.tunnel_api_supported == Some(true)
                    {
                        hint = " (Public API access denied; pass --no-public-api)".to_string();
                    } else if url.host_str() == Some("colab.research.google.com")
                        && s.public_api_supported == Some(true)
                    {
                        hint = " (Tunnel API access denied; pass --public-api)".to_string();
                    }
                }
            }
            if is_public_api && status == StatusCode::FORBIDDEN {
                hint.push_str(" Check Public API access and API enablement on your quota project, and verify serviceusage.services.use. Set COLAB_QUOTA_PROJECT if applicable, or try --no-public-api.");
            }
            let safe_endpoint = format!(
                "{}://{}{}",
                url.scheme(),
                url.host_str().unwrap_or(""),
                url.path()
            );
            return Err(HttpStatusError {
                status: Some(status),
                transient_transport: false,
                message: format!("Failed {method} {safe_endpoint}: {status}{hint}"),
            });
        }

        if let Some(store) = settings_store {
            let cur = store.load();
            if url.host_str() == Some("colaboratory.googleapis.com")
                && cur.public_api_supported == Some(false)
            {
                let _ = store.update(|st| {
                    st.public_api_supported = Some(true);
                    Ok(())
                });
            } else if url.host_str() == Some("colab.research.google.com")
                && cur.tunnel_api_supported == Some(false)
            {
                let _ = store.update(|st| {
                    st.tunnel_api_supported = Some(true);
                    Ok(())
                });
            }
        }

        let text = resp.text().await.map_err(transport_error)?;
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
            transient_transport: false,
            message: format!("JSON decode error: {e}"),
        })
    }

    pub async fn get_ccu_info(&self) -> Result<CcuInfo> {
        let url = Url::parse(&format!("{COLAB_DOMAIN}/tun/m/ccu-info"))?;
        Ok(self.issue_json(Method::GET, url, None, None).await?)
    }

    pub async fn get_subscription_public(
        &self,
        settings_store: Option<&SettingsStore>,
    ) -> Result<Value> {
        let url = Url::parse(&format!("{COLAB_PUBLIC_API}/v1beta/subscription"))?;
        Ok(self
            .issue_json(Method::GET, url, None, settings_store)
            .await?)
    }

    pub async fn get_usage_report(
        &self,
        settings_store: Option<&SettingsStore>,
    ) -> Result<UsageReport> {
        if self.use_public_api {
            if let Ok(sub_val) = self.get_subscription_public(settings_store).await {
                let active_cnt = self
                    .list_assignments_public(None)
                    .await
                    .ok()
                    .map(|v| v.len());
                let mut report = parse_public_subscription_usage(&sub_val, active_cnt);
                if report.current_balance.is_none() || report.consumption_rate_hourly.is_none() {
                    if let Ok(ccu) = self.get_ccu_info().await {
                        report.current_balance.get_or_insert(ccu.current_balance);
                        report
                            .consumption_rate_hourly
                            .get_or_insert(ccu.consumption_rate_hourly);
                        report
                            .assignments_count
                            .get_or_insert(ccu.assignments_count);
                    }
                }
                return Ok(report);
            }
            let ccu = self.get_ccu_info().await?;
            return Ok(UsageReport {
                source: "tunnel_api".to_string(),
                tier: None,
                current_balance: Some(ccu.current_balance),
                consumption_rate_hourly: Some(ccu.consumption_rate_hourly),
                assignments_count: Some(ccu.assignments_count),
            });
        }

        match self.get_ccu_info().await {
            Ok(ccu) => Ok(UsageReport {
                source: "tunnel_api".to_string(),
                tier: None,
                current_balance: Some(ccu.current_balance),
                consumption_rate_hourly: Some(ccu.consumption_rate_hourly),
                assignments_count: Some(ccu.assignments_count),
            }),
            Err(tun_err) => {
                if let Ok(sub_val) = self.get_subscription_public(settings_store).await {
                    let active_cnt = self
                        .list_assignments_public(None)
                        .await
                        .ok()
                        .map(|v| v.len());
                    Ok(parse_public_subscription_usage(&sub_val, active_cnt))
                } else {
                    Err(tun_err)
                }
            }
        }
    }

    pub async fn get_runtime_specs(
        &self,
        settings_store: Option<&SettingsStore>,
    ) -> RuntimeSpecsReport {
        let should_probe_public = self.use_public_api
            || self.quota_project.is_some()
            || settings_store
                .and_then(|s| s.load().public_api_supported)
                .unwrap_or(false);
        if should_probe_public {
            if let Ok(url) = Url::parse(&format!("{COLAB_PUBLIC_API}/v1beta/runtimespecs")) {
                if let Ok(val) = self.issue_json::<Value>(Method::GET, url, None, None).await {
                    let parsed = parse_public_runtime_specs_json(&val);
                    if !parsed.is_empty() {
                        return RuntimeSpecsReport {
                            source: "public_api".to_string(),
                            specs: parsed,
                        };
                    }
                }
            }
        }
        RuntimeSpecsReport {
            source: "builtin_catalog".to_string(),
            specs: builtin_runtime_specs(),
        }
    }

    pub async fn check_api_access_for_account(
        &self,
        settings_store: &SettingsStore,
        account: Option<&str>,
    ) -> (bool, bool) {
        let pub_ok = self.list_assignments_public(None).await.is_ok();
        let tun_ok = self.list_assignments_tunnel(None).await.is_ok();
        let acc_opt = account.map(|a| a.trim().to_ascii_lowercase());
        let _ = settings_store.update(|s| {
            s.public_api_supported = Some(pub_ok);
            s.tunnel_api_supported = Some(tun_ok);
            if let Some(ref acc) = acc_opt {
                if s.accounts.contains_key(acc) || acc != crate::state::DEFAULT_USER_ID {
                    let meta = s.accounts.entry(acc.clone()).or_default();
                    meta.public_api_supported = Some(pub_ok);
                    meta.tunnel_api_supported = Some(tun_ok);
                }
            }
            Ok(())
        });
        (pub_ok, tun_ok)
    }

    #[allow(dead_code)]
    pub async fn check_api_access(&self, settings_store: &SettingsStore) -> (bool, bool) {
        self.check_api_access_for_account(settings_store, None)
            .await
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
        let clean_ep = urlencoding::encode(endpoint);
        if self.use_public_api {
            let clean_id = endpoint.strip_prefix("runtimes/").unwrap_or(endpoint);
            let encoded_id = urlencoding::encode(clean_id);
            let pub_url = Url::parse(&format!("{COLAB_PUBLIC_API}/v1beta/runtimes/{encoded_id}"))?;
            let _ = self.issue_raw(Method::DELETE, pub_url, None, None).await?;
            return Ok(());
        }
        let url = Url::parse(&format!("{COLAB_DOMAIN}/tun/m/unassign/{clean_ep}"))?;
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
        targets: &[AllocationTarget],
        policy: AssignPolicy,
    ) -> Result<((String, RuntimeProxyInfo), AllocationTarget)> {
        if self.use_public_api {
            return allocate(targets, policy, |idx, budget| {
                self.try_assign_public(&targets[idx], budget)
            })
            .await;
        }
        // Keep one notebook ID per target so a timed-out POST can be reconciled by GET.
        let urls = targets
            .iter()
            .map(|target| {
                Self::build_assign_url(
                    Uuid::new_v4(),
                    target.variant,
                    target.accelerator,
                    target.shape,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        allocate(targets, policy, |idx, budget| {
            self.try_assign(&urls[idx], budget)
        })
        .await
    }

    async fn try_assign_public(
        &self,
        target: &AllocationTarget,
        budget: StdDuration,
    ) -> Result<(String, RuntimeProxyInfo), AttemptError> {
        let pub_url = Url::parse(&format!("{COLAB_PUBLIC_API}/v1beta/runtimes"))
            .map_err(|e| AttemptError::Fatal(e.into()))?;
        let variant_enum = match target.variant {
            Variant::Default => "VARIANT_DEFAULT",
            Variant::Gpu => "VARIANT_GPU",
            Variant::Tpu => "VARIANT_TPU",
        };
        let shape_enum = match target.shape {
            Shape::Standard => "SHAPE_STANDARD",
            Shape::HighRam => "SHAPE_HIGHMEM",
        };
        let mut spec = serde_json::json!({
            "variant": variant_enum,
            "shape": shape_enum,
        });
        if target.accelerator != Accelerator::NONE {
            spec["accelerator"] = Value::String(target.accelerator.as_str().to_string());
        }
        let payload = serde_json::json!({ "runtimeSpec": spec });
        let fut = self.issue_raw_with_body(Method::POST, pub_url, None, Some(&payload), None);
        let raw = match tokio::time::timeout(budget, fut).await {
            Ok(Ok(body)) => body,
            Ok(Err(err)) => return Err(AttemptError::from(err)),
            Err(_) => {
                return Err(AttemptError::Transient(
                    "public API runtime allocation timed out".into(),
                ))
            }
        };
        let r: Value = serde_json::from_str(&raw)
            .context("Malformed Public API runtime response")
            .map_err(AttemptError::Fatal)?;
        let conn = &r["connectionInfo"];
        let name = r["name"].as_str().unwrap_or("");
        let endpoint = conn["endpoint"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| name.strip_prefix("runtimes/").filter(|s| !s.is_empty()))
            .ok_or_else(|| {
                AttemptError::Fatal(anyhow::anyhow!(
                    "Public API allocation response missing runtime endpoint"
                ))
            })?
            .to_string();
        let url = conn["url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AttemptError::Fatal(anyhow::anyhow!(
                    "Public API allocation response missing proxy URL"
                ))
            })?
            .to_string();
        let token = conn["token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AttemptError::Fatal(anyhow::anyhow!(
                    "Public API allocation response missing proxy token"
                ))
            })?
            .to_string();
        let expires_in = conn["expireTime"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| (dt.with_timezone(&Utc) - Utc::now()).num_seconds().max(0))
            .unwrap_or(3600);
        Ok((
            endpoint,
            RuntimeProxyInfo {
                token,
                token_expires_in_seconds: expires_in,
                url,
            },
        ))
    }

    async fn try_assign(
        &self,
        url: &Url,
        budget: StdDuration,
    ) -> Result<(String, RuntimeProxyInfo), AttemptError> {
        enum Check {
            Assigned(String, RuntimeProxyInfo),
            Token(String),
        }

        fn parse_check(value: Value) -> Result<Check, AttemptError> {
            if let Some(endpoint) = value["endpoint"].as_str().filter(|s| !s.is_empty()) {
                let proxy = serde_json::from_value(value["runtimeProxyInfo"].clone())
                    .context("Malformed runtime proxy information")
                    .map_err(AttemptError::Fatal)?;
                return Ok(Check::Assigned(endpoint.to_owned(), proxy));
            }
            value["token"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| Check::Token(s.to_owned()))
                .ok_or_else(|| {
                    AttemptError::Fatal(anyhow::anyhow!(
                        "Missing XSRF token in assignment response"
                    ))
                })
        }

        let started = Instant::now();
        let check = || async {
            let value = self
                .issue_json(Method::GET, url.clone(), None, None)
                .await?;
            parse_check(value)
        };
        let xsrf = match tokio::time::timeout(budget, check()).await {
            Ok(Ok(Check::Assigned(endpoint, proxy))) => return Ok((endpoint, proxy)),
            Ok(Ok(Check::Token(token))) => token,
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(AttemptError::Transient(
                    "assignment lookup timed out".into(),
                ))
            }
        };
        let remaining = budget.saturating_sub(started.elapsed());
        // Reserve part of this attempt for a same-notebook lookup after an uncertain POST.
        let reserve = (remaining / 4).min(StdDuration::from_secs(5));
        let post_budget = remaining - reserve;
        if post_budget.is_zero() {
            return Err(AttemptError::Transient(
                "assignment attempt timed out before POST".into(),
            ));
        }
        let post = self.issue_json::<Value>(
            Method::POST,
            url.clone(),
            Some(vec![("X-Goog-Colab-Token", xsrf.as_str())]),
            None,
        );
        let reason = match tokio::time::timeout(post_budget, post).await {
            Ok(Ok(value)) => match parse_check(value) {
                Ok(Check::Assigned(endpoint, proxy)) => return Ok((endpoint, proxy)),
                _ => {
                    return Err(AttemptError::Fatal(anyhow::anyhow!(
                        "Malformed allocation response. Check `colab sessions` before retrying."
                    )))
                }
            },
            Ok(Err(err)) => match AttemptError::from(err) {
                AttemptError::Transient(reason) => reason,
                err => return Err(err),
            },
            Err(_) => "allocation request timed out".into(),
        };
        match tokio::time::timeout(budget.saturating_sub(started.elapsed()), check()).await {
            Ok(Ok(Check::Assigned(endpoint, proxy))) => Ok((endpoint, proxy)),
            Ok(Ok(Check::Token(_))) => Err(AttemptError::Transient(reason)),
            // Do not risk allocating another VM when the previous outcome is unknown.
            _ => Err(AttemptError::Fatal(anyhow::anyhow!(
                "{reason}; could not confirm the allocation outcome. Check `colab sessions` before retrying."
            ))),
        }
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
            .await
            .map_err(|e| e.without_url())?
            .text()
            .await
            .map_err(|e| e.without_url())?;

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
            .await
            .map_err(|e| e.without_url())?
            .text()
            .await
            .map_err(|e| e.without_url())?;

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
            .await
            .map_err(|e| e.without_url())?;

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

const CONTENTS_UPLOAD_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const CONTENTS_UPLOAD_MAX_BYTES: u64 = 512 * 1024 * 1024;

fn build_contents_upload_payload(
    filename: &str,
    remote_path: &str,
    chunk_bytes: &[u8],
    chunk_index: Option<i32>,
) -> Value {
    let mut payload = serde_json::json!({
        "name": filename,
        "path": remote_path,
        "type": "file",
        "format": "base64",
        "content": B64.encode(chunk_bytes),
    });
    if let Some(c) = chunk_index {
        payload["chunk"] = Value::from(c);
    }
    payload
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
        let resp = self
            .http
            .get(url)
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
            .header("X-Colab-Runtime-Proxy-Token", &self.token)
            .send()
            .await
            .map_err(|e| e.without_url())?;
        if resp.status() == StatusCode::NOT_FOUND {
            bail!("File or directory not found: {remote_path}");
        }
        Ok(resp
            .error_for_status()
            .map_err(|e| e.without_url())?
            .json()
            .await
            .map_err(|e| e.without_url())?)
    }

    pub async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<()> {
        let mut file = fs::File::open(local_path)?;
        let total_len = file.metadata()?.len();
        if total_len > CONTENTS_UPLOAD_MAX_BYTES {
            bail!(
                "Local file '{}' ({total_len} B) exceeds 512 MiB Jupyter Contents upload limit; transfer large archives over `colab ssh` instead.",
                local_path.display()
            );
        }
        let filename = remote_path.rsplit('/').next().unwrap_or(remote_path);
        let url = self.build_url(remote_path, None)?;

        if total_len <= CONTENTS_UPLOAD_CHUNK_BYTES as u64 {
            let mut bytes = Vec::with_capacity(total_len as usize);
            std::io::Read::read_to_end(&mut file, &mut bytes)?;
            let payload = build_contents_upload_payload(filename, remote_path, &bytes, None);
            self.http
                .put(url)
                .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
                .header("X-Colab-Runtime-Proxy-Token", &self.token)
                .json(&payload)
                .send()
                .await
                .map_err(|e| e.without_url())?
                .error_for_status()
                .map_err(|e| e.without_url())?;
            return Ok(());
        }

        let mut buf = vec![0u8; CONTENTS_UPLOAD_CHUNK_BYTES];
        let mut offset = 0u64;
        let mut step = 1i32;
        loop {
            let mut filled = 0usize;
            while filled < buf.len() {
                let n = std::io::Read::read(&mut file, &mut buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            offset += filled as u64;
            let is_last = offset >= total_len || filled < buf.len();
            let chunk_opt = if step == 1 && is_last {
                None
            } else if is_last {
                Some(-1)
            } else {
                Some(step)
            };
            let payload =
                build_contents_upload_payload(filename, remote_path, &buf[..filled], chunk_opt);
            self.http
                .put(url.clone())
                .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
                .header("X-Colab-Runtime-Proxy-Token", &self.token)
                .json(&payload)
                .send()
                .await
                .map_err(|e| e.without_url())?
                .error_for_status()
                .map_err(|e| e.without_url())?;
            if is_last {
                break;
            }
            step = step.saturating_add(1);
        }
        Ok(())
    }

    pub async fn download(&self, remote_path: &str, local_path: &Path) -> Result<()> {
        let url = self.build_url(remote_path, Some("1"))?;
        let resp = self
            .http
            .get(url)
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
            .header("X-Colab-Runtime-Proxy-Token", &self.token)
            .send()
            .await
            .map_err(|e| e.without_url())?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Err(HttpStatusError {
                status: Some(StatusCode::NOT_FOUND),
                transient_transport: false,
                message: format!("File or directory not found: {remote_path}"),
            }
            .into());
        }
        let data: Value = resp
            .error_for_status()
            .map_err(|e| e.without_url())?
            .json()
            .await
            .map_err(|e| e.without_url())?;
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
        let resp = self
            .http
            .delete(url)
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT)
            .header("X-Colab-Runtime-Proxy-Token", &self.token)
            .send()
            .await
            .map_err(|e| e.without_url())?;
        if resp.status() == StatusCode::NOT_FOUND {
            bail!("File or directory not found: {remote_path}");
        }
        resp.error_for_status().map_err(|e| e.without_url())?;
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

        let single = super::build_contents_upload_payload("a.py", "dir/a.py", b"print(1)", None);
        assert!(single.get("chunk").is_none());
        let first = super::build_contents_upload_payload("b.bin", "b.bin", b"123", Some(1));
        let last = super::build_contents_upload_payload("b.bin", "b.bin", b"456", Some(-1));
        assert_eq!(first["chunk"].as_i64(), Some(1));
        assert_eq!(last["chunk"].as_i64(), Some(-1));
    }
}

#[cfg(test)]
mod allocation_tests {
    use super::*;
    use std::future::ready;

    #[test]
    fn chains_keep_order_and_only_request_supported_shapes() {
        let gpu = parse_gpu_chain("a100, l4, t4").unwrap();
        assert_eq!(gpu, [Accelerator::A100, Accelerator::L4, Accelerator::T4]);
        for (accelerator, high_ram) in gpu.into_iter().zip([true, false, true]) {
            let target = AllocationTarget::new(Variant::Gpu, accelerator, true);
            let url = ColabClient::build_assign_url(
                Uuid::nil(),
                target.variant,
                target.accelerator,
                target.shape,
            )
            .unwrap();
            assert_eq!(
                url.query_pairs()
                    .any(|(key, value)| key == "shape" && value == "hm"),
                high_ram
            );
        }
        assert_eq!(
            parse_tpu_chain("v6e,v5e-1").unwrap(),
            [Accelerator::V6E1, Accelerator::V5E1]
        );
        assert_eq!(
            AllocationTarget::new(Variant::Tpu, Accelerator::V6E1, true).shape,
            Shape::Standard
        );
        for invalid in ["A100,RTX5090", "", "T4,", "T4,,L4", "V100"] {
            assert!(parse_gpu_chain(invalid).is_err(), "accepted {invalid:?}");
        }
    }

    #[tokio::test]
    async fn fallback_skips_rejection_and_records_the_winner() {
        let targets = [Accelerator::H100, Accelerator::A100, Accelerator::L4]
            .map(|acc| AllocationTarget::new(Variant::Gpu, acc, true));
        let mut visited = Vec::new();
        let (result, target) = allocate(
            &targets,
            AssignPolicy {
                retries: 0,
                wait: StdDuration::ZERO,
            },
            |idx, budget| {
                assert_eq!(budget, StdDuration::from_secs(45));
                visited.push(idx);
                ready(match idx {
                    0 => Err(AttemptError::Rejected("HTTP 400".into())),
                    1 => Err(AttemptError::Transient("HTTP 503".into())),
                    _ => Ok("assigned"),
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(visited, [0, 1, 2]);
        assert_eq!(result, "assigned");
        assert_eq!(target, targets[2]);
    }

    #[tokio::test]
    async fn tpu_attempts_have_a_longer_budget_and_respect_wait() {
        let targets = [AllocationTarget::new(
            Variant::Tpu,
            Accelerator::V6E1,
            false,
        )];
        for (wait, cap) in [(0, 120), (60, 60), (180, 120)] {
            let policy = AssignPolicy {
                retries: 0,
                wait: StdDuration::from_secs(wait),
            };
            let (_, selected) = allocate(&targets, policy, |_, budget| {
                assert!(budget <= StdDuration::from_secs(cap));
                assert!(budget > StdDuration::from_secs(cap - 1));
                ready(Ok(()))
            })
            .await
            .unwrap();
            assert_eq!(selected, targets[0]);
        }
    }

    #[tokio::test]
    async fn short_wait_caps_attempt_and_does_not_start_another_after_expiry() {
        let targets = [AllocationTarget::new(
            Variant::Gpu,
            Accelerator::A100,
            false,
        )];
        let wait = StdDuration::from_millis(40);
        let mut attempts = 0;
        let result =
            allocate::<(), _>(&targets, AssignPolicy { retries: 10, wait }, |_, budget| {
                attempts += 1;
                assert!(budget <= wait);
                async move {
                    tokio::time::sleep(budget).await;
                    Err(AttemptError::Transient("HTTP 503".into()))
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn fatal_error_never_falls_back() {
        let targets = [Accelerator::A100, Accelerator::T4]
            .map(|acc| AllocationTarget::new(Variant::Gpu, acc, false));
        let error = allocate::<(), _>(
            &targets,
            AssignPolicy {
                retries: 1,
                wait: StdDuration::ZERO,
            },
            |idx, _| {
                assert_eq!(idx, 0);
                ready(Err(AttemptError::Fatal(anyhow::anyhow!(
                    "unknown allocation outcome"
                ))))
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("unknown allocation outcome"));
    }
}

pub fn filter_untracked_assignments<'a, I>(
    assignments: &'a [ListedAssignment],
    tracked_endpoints: I,
) -> Vec<&'a ListedAssignment>
where
    I: IntoIterator<Item = &'a str>,
{
    let tracked: std::collections::HashSet<&str> = tracked_endpoints.into_iter().collect();
    assignments
        .iter()
        .filter(|a| !a.endpoint.is_empty() && !tracked.contains(a.endpoint.as_str()))
        .collect()
}

pub fn resolve_untracked_assignment_query<'a>(
    assignments: &'a [ListedAssignment],
    query: &str,
) -> std::result::Result<Option<&'a ListedAssignment>, Vec<&'a str>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(None);
    }
    if let Some(exact) = assignments.iter().find(|a| a.endpoint == q) {
        return Ok(Some(exact));
    }
    if q.len() < 3 {
        return Ok(None);
    }
    let q_lower = q.to_ascii_lowercase();
    let prefix_hits: Vec<&'a ListedAssignment> = assignments
        .iter()
        .filter(|a| a.endpoint.to_ascii_lowercase().starts_with(&q_lower))
        .collect();
    match prefix_hits.len() {
        0 => Ok(None),
        1 => Ok(Some(prefix_hits[0])),
        _ => Err(prefix_hits
            .into_iter()
            .map(|a| a.endpoint.as_str())
            .collect()),
    }
}

#[cfg(test)]
mod untracked_stop_tests {
    use super::*;

    fn sample_assignment(ep: &str, acc: &str) -> ListedAssignment {
        ListedAssignment {
            accelerator: acc.to_string(),
            endpoint: ep.to_string(),
            variant_name: "GPU".to_string(),
            machine_shape_name: "HIGH_RAM".to_string(),
            runtime_proxy_info: RuntimeProxyInfo {
                token: String::new(),
                token_expires_in_seconds: 3600,
                url: String::new(),
            },
        }
    }

    #[test]
    fn filters_untracked_and_resolves_exact_or_unique_prefix_endpoints() {
        let list = vec![
            sample_assignment("gpu-l4-s-tracked111", "L4"),
            sample_assignment("gpu-t4-hm-use1c0-1fraufnx5qq5", "T4"),
            sample_assignment("gpu-a100-s-use1c0-9zzzzzzzz", "A100"),
        ];

        let untracked = filter_untracked_assignments(&list, ["gpu-l4-s-tracked111"]);
        assert_eq!(untracked.len(), 2);
        assert_eq!(untracked[0].endpoint, "gpu-t4-hm-use1c0-1fraufnx5qq5");

        assert_eq!(
            resolve_untracked_assignment_query(&list, "gpu-t4-hm-use1c0-1fraufnx5qq5")
                .unwrap()
                .unwrap()
                .accelerator,
            "T4"
        );
        assert_eq!(
            resolve_untracked_assignment_query(&list, "gpu-t4")
                .unwrap()
                .unwrap()
                .endpoint,
            "gpu-t4-hm-use1c0-1fraufnx5qq5"
        );
        assert!(resolve_untracked_assignment_query(&list, "gp")
            .unwrap()
            .is_none());
        assert!(resolve_untracked_assignment_query(&list, "gpu-").is_err());
    }

    #[test]
    fn parses_public_runtime_specs_and_subscription_usage_and_includes_g4_blackwell() {
        let catalog = builtin_runtime_specs();
        assert!(catalog
            .iter()
            .any(|s| s.variant == "GPU" && s.accelerator == "G4" && s.shapes == ["STANDARD"]));
        assert!(catalog
            .iter()
            .any(|s| s.accelerator == "A100" && s.shapes == ["STANDARD", "HIGH_RAM"]));

        let raw_specs = serde_json::json!({
            "runtimeSpecs": [
                { "variant": "VARIANT_GPU", "accelerator": "G4", "shape": "SHAPE_STANDARD" },
                { "variant": "VARIANT_GPU", "accelerator": "A100", "shape": "SHAPE_STANDARD" },
                { "variant": "VARIANT_GPU", "accelerator": "A100", "shape": "SHAPE_HIGHMEM" }
            ]
        });
        let parsed_specs = parse_public_runtime_specs_json(&raw_specs);
        assert_eq!(parsed_specs.len(), 2);
        assert_eq!(parsed_specs[0].accelerator, "G4");
        assert_eq!(parsed_specs[0].shapes, vec!["STANDARD"]);
        assert_eq!(parsed_specs[1].accelerator, "A100");
        assert_eq!(parsed_specs[1].shapes, vec!["STANDARD", "HIGH_RAM"]);

        let sub = serde_json::json!({
            "subscriptionTier": "SUBSCRIPTION_TIER_PRO_PLUS",
            "computeUnitsBalance": 412.5,
            "consumptionRateHourly": 5.32
        });
        let report = parse_public_subscription_usage(&sub, Some(2));
        assert_eq!(report.tier.as_deref(), Some("PRO_PLUS"));
        assert_eq!(report.current_balance, Some(412.5));
        assert_eq!(report.assignments_count, Some(2));
        let formatted = format_usage_report(&report);
        assert!(formatted.contains("Subscription tier: PRO_PLUS"));
        assert!(formatted.contains("412.50 compute units"));
        assert!(formatted.contains("Active assignments: 2"));
    }
}
