use crate::state::{Settings, SettingsStore, UpdateNotice};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use futures_util::StreamExt;
use reqwest::{header, Client, StatusCode, Url};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration as StdDuration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const WINGET_PACKAGE_ID: &str = "dedsecorg.ColabCli";
pub const AUTO_CHECK_INTERVAL_HOURS: i64 = 6;
pub const BG_FAILURE_BACKOFF_MINUTES: i64 = 30;

fn failure_backoff_timestamp(now: DateTime<Utc>) -> DateTime<Utc> {
    now - Duration::hours(AUTO_CHECK_INTERVAL_HOURS) + Duration::minutes(BG_FAILURE_BACKOFF_MINUTES)
}

const GH_API_HOST: &str = concat!("api", ".", "github", ".", "com");
const REPO_RELEASES_WEB: &str = concat!(
    "https",
    "://",
    "github",
    ".",
    "com/dedsecorg/colab-cli-rs/releases"
);
const UPDATE_USER_AGENT: &str = concat!(
    "colab-cli-rs (",
    "https",
    "://",
    "github",
    ".",
    "com/dedsecorg/colab-cli-rs)"
);
const MIN_BINARY_BYTES: u64 = 64 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 16 * 1024;
const MAX_NOTICES_BYTES: usize = 64 * 1024;
const MAX_UPDATE_REDIRECTS: usize = 6;
const BG_CHECK_TIMEOUT_MS: u64 = 3_500;
const BG_DOWNLOAD_TIMEOUT_SECS: u64 = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self> {
        let clean = normalize_version_str(raw);
        if clean.is_empty() {
            bail!("Empty version string");
        }
        let without_build = clean.split('+').next().unwrap_or(&clean);
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) => {
                if p.trim().is_empty() {
                    bail!("Invalid empty pre-release in version '{raw}'");
                }
                (c, Some(p.trim().to_string()))
            }
            None => (without_build, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() < 2 || parts.len() > 3 {
            bail!("Invalid semantic version '{raw}'");
        }
        let major: u64 = parts[0]
            .parse()
            .with_context(|| format!("Invalid major version in '{raw}'"))?;
        let minor: u64 = parts[1]
            .parse()
            .with_context(|| format!("Invalid minor version in '{raw}'"))?;
        let patch: u64 = if parts.len() == 3 {
            parts[2]
                .parse()
                .with_context(|| format!("Invalid patch version in '{raw}'"))?
        } else {
            0
        };
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut a_iter = a.split('.');
    let mut b_iter = b.split('.');
    loop {
        match (a_iter.next(), b_iter.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(sa), Some(sb)) => {
                let ord = match (sa.parse::<u64>(), sb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => sa.cmp(sb),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        match self
            .major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
        {
            Ordering::Equal => match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(pa), Some(pb)) => compare_prerelease(pa, pb),
            },
            non_eq => non_eq,
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

pub fn normalize_version_str(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

pub fn is_remote_newer(current: &str, candidate: &str) -> bool {
    match (SemVer::parse(current), SemVer::parse(candidate)) {
        (Ok(cur), Ok(cand)) => cand > cur,
        _ => false,
    }
}

pub fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn effective_auto_update(settings: &Settings) -> (bool, Option<bool>) {
    let env_override = std::env::var("COLAB_AUTO_UPDATE")
        .ok()
        .and_then(|v| parse_env_bool(&v));
    let effective = env_override.unwrap_or(settings.auto_update);
    (effective, env_override)
}

pub fn effective_update_check(settings: &Settings) -> (bool, Option<bool>) {
    let env_override = std::env::var("COLAB_UPDATE_CHECK")
        .ok()
        .and_then(|v| parse_env_bool(&v));
    let effective = env_override.unwrap_or(settings.enable_update_check);
    (effective, env_override)
}

pub fn effective_update_url(settings: &Settings) -> String {
    if let Ok(raw) = std::env::var("COLAB_UPDATE_URL") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    settings.update_url.clone()
}

pub fn is_check_due(settings: &Settings, now: DateTime<Utc>) -> bool {
    match settings.last_check {
        None => true,
        Some(last) => {
            if last > now {
                return true;
            }
            now.signed_duration_since(last) >= Duration::hours(AUTO_CHECK_INTERVAL_HOURS)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub html_url: String,
    pub published_at: Option<String>,
    pub exe_asset_name: String,
    pub exe_download_url: String,
    pub exe_size: Option<u64>,
    pub sha256_download_url: Option<String>,
    pub inline_sha256: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    pub check_only: bool,
    pub force: bool,
    pub target_tag: Option<String>,
    pub current_version_override: Option<String>,
    pub exe_override: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateOutcome {
    pub current_version: String,
    pub target_version: String,
    pub tag_name: String,
    pub html_url: String,
    pub update_available: bool,
    pub updated: bool,
    pub check_only: bool,
    pub verified_sha256: Option<String>,
    pub executable_path: Option<String>,
    pub backup_path: Option<String>,
    pub winget_managed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateStatusSnapshot {
    pub current_version: String,
    pub auto_update: bool,
    pub auto_update_saved: bool,
    pub auto_update_env_override: Option<bool>,
    pub enable_update_check: bool,
    pub enable_update_check_saved: bool,
    pub update_check_env_override: Option<bool>,
    pub latest_version: Option<String>,
    pub last_check: Option<String>,
    pub update_url: String,
    pub settings_path: String,
    pub executable_path: Option<String>,
    pub winget_managed: bool,
}

pub fn snapshot_status(store: &SettingsStore) -> UpdateStatusSnapshot {
    let settings = store.load();
    let (auto_eff, auto_env) = effective_auto_update(&settings);
    let (check_eff, check_env) = effective_update_check(&settings);
    let resolved_exe = std::env::current_exe()
        .ok()
        .map(|p| resolve_install_exe_path(&p));
    let winget_managed = resolved_exe
        .as_deref()
        .map(is_winget_managed_path)
        .unwrap_or(false);
    let exe_path = resolved_exe.map(|p| p.display().to_string());
    UpdateStatusSnapshot {
        current_version: CURRENT_VERSION.to_string(),
        auto_update: auto_eff,
        auto_update_saved: settings.auto_update,
        auto_update_env_override: auto_env,
        enable_update_check: check_eff,
        enable_update_check_saved: settings.enable_update_check,
        update_check_env_override: check_env,
        latest_version: settings.latest_version.clone(),
        last_check: settings.last_check.map(|ts| ts.to_rfc3339()),
        update_url: effective_update_url(&settings),
        settings_path: store.path().display().to_string(),
        executable_path: exe_path,
        winget_managed,
    }
}

pub fn set_auto_update(store: &SettingsStore, mode: Option<bool>) -> Result<(Settings, bool)> {
    let mut final_val = false;
    let updated = store.update(|s| {
        let next = mode.unwrap_or(!s.auto_update);
        s.auto_update = next;
        if next {
            s.enable_update_check = true;
        }
        final_val = next;
        Ok(())
    })?;
    Ok((updated, final_val))
}

pub fn set_update_check(store: &SettingsStore, mode: Option<bool>) -> Result<(Settings, bool)> {
    let mut final_val = true;
    let updated = store.update(|s| {
        let next = mode.unwrap_or(!s.enable_update_check);
        s.enable_update_check = next;
        final_val = next;
        Ok(())
    })?;
    Ok((updated, final_val))
}

fn is_safe_release_tag(tag: &str) -> bool {
    let t = tag.trim();
    !t.is_empty()
        && t.len() <= 64
        && !t.contains("..")
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

fn is_trusted_update_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if matches!(
        h.as_str(),
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "raw.githubusercontent.com"
            | "codeload.github.com"
            | "127.0.0.1"
            | "::1"
            | "localhost"
    ) {
        return true;
    }
    std::env::var("COLAB_ALLOW_CUSTOM_UPDATE_HOST")
        .ok()
        .and_then(|v| parse_env_bool(&v))
        .unwrap_or(false)
}

fn validate_update_endpoint_url(raw: &str) -> Result<()> {
    let parsed = Url::parse(raw).with_context(|| format!("Invalid update URL '{raw}'"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Update URL '{raw}' must not embed userinfo credentials");
    }
    let host = parsed.host_str().unwrap_or("").trim_matches(['[', ']']);
    match parsed.scheme() {
        "https" => {
            if !is_trusted_update_host(host) {
                bail!(
                    "Untrusted update host '{host}' in '{raw}' is blocked (set COLAB_ALLOW_CUSTOM_UPDATE_HOST=1 to allow custom mirrors)"
                );
            }
            Ok(())
        }
        "http" => {
            if matches!(host, "127.0.0.1" | "::1" | "localhost") {
                Ok(())
            } else {
                bail!("Insecure HTTP update URL '{raw}' is blocked; use https://")
            }
        }
        other => bail!("Unsupported update URL scheme '{other}' in '{raw}'"),
    }
}

pub fn build_release_api_urls(
    base_update_url: &str,
    target_tag: Option<&str>,
) -> Result<Vec<String>> {
    let base = base_update_url.trim().trim_end_matches('/');
    if base.is_empty() {
        bail!("Update URL cannot be empty");
    }
    validate_update_endpoint_url(base)?;
    let Some(raw_tag) = target_tag else {
        return Ok(vec![base.to_string()]);
    };
    let tag = raw_tag.trim();
    if !is_safe_release_tag(tag) {
        bail!("Invalid release tag '{tag}'");
    }
    let releases_root = if let Some(prefix) = base.strip_suffix("/releases/latest") {
        format!("{prefix}/releases")
    } else if let Some((prefix, _)) = base.split_once("/releases/tags/") {
        format!("{prefix}/releases")
    } else {
        base.to_string()
    };

    let mut urls = Vec::new();
    if let Some(without_v) = tag.strip_prefix('v').or_else(|| tag.strip_prefix('V')) {
        urls.push(format!("{releases_root}/tags/v{without_v}"));
        urls.push(format!("{releases_root}/tags/{without_v}"));
    } else {
        urls.push(format!("{releases_root}/tags/v{tag}"));
        urls.push(format!("{releases_root}/tags/{tag}"));
    }
    urls.dedup();
    Ok(urls)
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn release_candidate_asset_names_for_target(
    target_os: &str,
    target_arch: &str,
) -> &'static [&'static str] {
    match (target_os, target_arch) {
        ("windows", "aarch64") => &["colab-arm64.exe", "colab-windows-arm64.exe"],
        ("windows", _) => &["colab.exe", "colab-x86_64.exe"],
        (_, "aarch64") => &["colab-arm64", "colab", "colab-arm64.exe"],
        _ => &["colab", "colab.exe"],
    }
}

pub fn parse_release_json(v: &Value) -> Result<ReleaseInfo> {
    parse_release_json_for_target(v, std::env::consts::OS, std::env::consts::ARCH)
}

pub fn parse_release_json_for_target(
    v: &Value,
    target_os: &str,
    target_arch: &str,
) -> Result<ReleaseInfo> {
    let tag_name = v["tag_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("GitHub release response is missing 'tag_name'"))?
        .to_string();
    let version = normalize_version_str(&tag_name);
    if version.is_empty() {
        bail!("Release tag '{tag_name}' did not contain a valid version");
    }
    let html_url = v["html_url"]
        .as_str()
        .unwrap_or(REPO_RELEASES_WEB)
        .to_string();
    let published_at = v["published_at"].as_str().map(|s| s.to_string());

    let assets = v["assets"]
        .as_array()
        .ok_or_else(|| anyhow!("Release '{tag_name}' contains no downloadable assets"))?;

    let candidate_names = release_candidate_asset_names_for_target(target_os, target_arch);

    let mut chosen_exe: Option<&Value> = None;
    let mut chosen_name = String::new();
    for want in candidate_names {
        if let Some(found) = assets.iter().find(|a| {
            a["name"]
                .as_str()
                .map(|n| n.eq_ignore_ascii_case(want))
                .unwrap_or(false)
        }) {
            chosen_exe = Some(found);
            chosen_name = found["name"].as_str().unwrap_or(want).to_string();
            break;
        }
    }

    let primary_expected = candidate_names.first().copied().unwrap_or("colab.exe");
    let exe_asset = chosen_exe.ok_or_else(|| {
        anyhow!(
            "Release '{tag_name}' does not include a prebuilt '{primary_expected}' binary asset for {target_os}/{target_arch}"
        )
    })?;

    let exe_download_url = exe_asset["browser_download_url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Asset '{chosen_name}' is missing 'browser_download_url'"))?
        .to_string();
    let exe_size = exe_asset["size"].as_u64();

    let inline_sha256 = exe_asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| is_valid_sha256_hex(h));

    let expected_sha_asset = format!("{chosen_name}.sha256");
    let sha256_download_url = assets
        .iter()
        .find(|a| {
            a["name"]
                .as_str()
                .map(|n| n.eq_ignore_ascii_case(&expected_sha_asset))
                .unwrap_or(false)
        })
        .and_then(|a| a["browser_download_url"].as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    Ok(ReleaseInfo {
        tag_name,
        version,
        html_url,
        published_at,
        exe_asset_name: chosen_name,
        exe_download_url,
        exe_size,
        sha256_download_url,
        inline_sha256,
    })
}

pub fn parse_sha256_checksum(raw: &str, expected_filename: &str) -> Result<String> {
    let mut saw_named_entry = false;
    let mut bare_hex: Option<String> = None;
    let mut bare_count = 0usize;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((left, right)) = trimmed.split_once('=') {
            let candidate = right.trim().to_ascii_lowercase();
            if is_valid_sha256_hex(&candidate) {
                saw_named_entry = true;
                if left
                    .to_ascii_lowercase()
                    .contains(&expected_filename.to_ascii_lowercase())
                {
                    return Ok(candidate);
                }
                continue;
            }
        }
        let mut parts = trimmed.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let candidate = first.trim().to_ascii_lowercase();
        if !is_valid_sha256_hex(&candidate) {
            continue;
        }
        if let Some(rest_name) = parts.next() {
            saw_named_entry = true;
            let clean_name = rest_name
                .trim_start_matches('*')
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(rest_name);
            if clean_name.eq_ignore_ascii_case(expected_filename) {
                return Ok(candidate);
            }
        } else {
            bare_count += 1;
            bare_hex.get_or_insert(candidate);
        }
    }
    if !saw_named_entry && bare_count == 1 {
        if let Some(hex) = bare_hex {
            return Ok(hex);
        }
    }
    bail!("Could not parse an unambiguous 64-character SHA-256 digest for '{expected_filename}'")
}

fn ambient_github_token_for_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if !parsed
        .host_str()
        .map(|h| h.eq_ignore_ascii_case(GH_API_HOST))
        .unwrap_or(false)
    {
        return None;
    }
    std::env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

fn has_ambient_proxy_env() -> bool {
    [
        "COLAB_PROXY",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .into_iter()
    .any(|k| {
        std::env::var_os(k)
            .as_deref()
            .is_some_and(|v| !v.is_empty())
    })
}

async fn build_pinned_hop_client(parsed: &Url) -> Result<Client> {
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("Update URL '{}' is missing a valid host", parsed))?;
    let clean_host = raw_host.trim_matches(['[', ']']);
    let is_loopback = matches!(clean_host, "127.0.0.1" | "::1" | "localhost");

    let mut builder = Client::builder()
        .user_agent(UPDATE_USER_AGENT)
        .connect_timeout(StdDuration::from_secs(10))
        .timeout(StdDuration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());

    if let Ok(explicit_proxy) = std::env::var("COLAB_PROXY") {
        let trimmed = explicit_proxy.trim();
        if !trimmed.is_empty() && !is_loopback {
            builder = builder.proxy(reqwest::Proxy::all(trimmed)?);
            return Ok(builder.build()?);
        }
    }

    if is_loopback {
        builder = builder.no_proxy();
    } else if !has_ambient_proxy_env() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((clean_host, port))
            .await
            .with_context(|| format!("DNS lookup failed for update host '{clean_host}'"))?
            .collect();
        if addrs.is_empty() {
            bail!("DNS lookup returned no addresses for update host '{clean_host}'");
        }
        for addr in &addrs {
            if crate::browse::is_blocked_ip(addr.ip()) {
                bail!(
                    "Update host '{clean_host}' resolved to blocked private/loopback IP '{}'",
                    addr.ip()
                );
            }
        }
        if clean_host.parse::<std::net::IpAddr>().is_err() {
            builder = builder.resolve_to_addrs(clean_host, &addrs);
        }
    }

    Ok(builder.build()?)
}

async fn github_get(_http: &Client, url: &str, accept_json: bool) -> Result<reqwest::Response> {
    let mut current_url = url.to_string();
    for hop in 0..=MAX_UPDATE_REDIRECTS {
        validate_update_endpoint_url(&current_url)?;
        let parsed = Url::parse(&current_url)?;
        let is_gh_api = parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(GH_API_HOST));
        let hop_client = build_pinned_hop_client(&parsed).await?;

        let build_req = |token: Option<&str>| {
            let mut req = hop_client
                .get(parsed.clone())
                .header("User-Agent", UPDATE_USER_AGENT);
            if accept_json && (is_gh_api || hop == 0) {
                req = req.header("Accept", "application/vnd.github+json");
                if is_gh_api {
                    req = req.header("X-GitHub-Api-Version", "2022-11-28");
                }
            }
            if let Some(tok) = token {
                req = req.bearer_auth(tok);
            }
            req
        };

        let resp = if let Some(tok) = ambient_github_token_for_url(&current_url) {
            let first = build_req(Some(&tok)).send().await?;
            if matches!(
                first.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ) {
                build_req(None).send().await?
            } else {
                first
            }
        } else {
            build_req(None).send().await?
        };

        if resp.status().is_redirection() {
            if hop == MAX_UPDATE_REDIRECTS {
                bail!(
                    "Exceeded maximum HTTP redirects ({MAX_UPDATE_REDIRECTS}) while fetching '{url}'"
                );
            }
            let loc = resp
                .headers()
                .get(header::LOCATION)
                .ok_or_else(|| {
                    anyhow!("HTTP redirect from '{current_url}' missing Location header")
                })?
                .to_str()
                .context("HTTP redirect Location header contained invalid ASCII")?;
            current_url = parsed
                .join(loc)
                .with_context(|| format!("Invalid redirect Location '{loc}' from '{current_url}'"))?
                .to_string();
            continue;
        }

        return Ok(resp);
    }
    bail!("Exceeded maximum HTTP redirects while fetching '{url}'")
}

pub fn sanitize_notice_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(512));
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
        if out.len() >= 512 {
            break;
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn notice_affects_version(affects: &str, current_version: &str) -> bool {
    let spec = affects.trim();
    if spec.is_empty() {
        return false;
    }
    if spec == "*" || spec.eq_ignore_ascii_case("all") {
        return true;
    }
    let Ok(cur) = SemVer::parse(current_version) else {
        return normalize_version_str(spec) == normalize_version_str(current_version);
    };
    spec.split(',').all(|clause| {
        let c = clause.trim();
        if c.is_empty() {
            return false;
        }
        let (op, ver_str) = if let Some(rest) = c.strip_prefix(">=") {
            (">=", rest)
        } else if let Some(rest) = c.strip_prefix("<=") {
            ("<=", rest)
        } else if let Some(rest) = c.strip_prefix("!=") {
            ("!=", rest)
        } else if let Some(rest) = c.strip_prefix("==") {
            ("==", rest)
        } else if let Some(rest) = c.strip_prefix('>') {
            (">", rest)
        } else if let Some(rest) = c.strip_prefix('<') {
            ("<", rest)
        } else if let Some(rest) = c.strip_prefix('=') {
            ("==", rest)
        } else {
            ("==", c)
        };
        let Ok(bound) = SemVer::parse(ver_str) else {
            return false;
        };
        match op {
            ">=" => cur >= bound,
            "<=" => cur <= bound,
            ">" => cur > bound,
            "<" => cur < bound,
            "!=" => cur != bound,
            _ => cur == bound,
        }
    })
}

async fn refresh_remote_notices(http: &Client, store: &SettingsStore) -> Vec<UpdateNotice> {
    let notices_url = store.load().notices_url;
    let trimmed = notices_url.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(resp) = github_get(http, trimmed, false).await else {
        return store.load().update_notices;
    };
    if !resp.status().is_success() {
        return store.load().update_notices;
    }
    let Ok(bytes) = resp.bytes().await else {
        return store.load().update_notices;
    };
    if bytes.len() > MAX_NOTICES_BYTES {
        return store.load().update_notices;
    }
    let Ok(parsed_val) = serde_json::from_slice::<Value>(&bytes) else {
        return store.load().update_notices;
    };
    let arr_opt = parsed_val
        .as_array()
        .or_else(|| parsed_val.get("notices").and_then(|v| v.as_array()));
    let Some(arr) = arr_opt else {
        return store.load().update_notices;
    };

    let mut clean_notices = Vec::new();
    for item in arr.iter().take(16) {
        let affects = item
            .get("affects")
            .and_then(|v| v.as_str())
            .map(sanitize_notice_text)
            .unwrap_or_default();
        let message = item
            .get("message")
            .and_then(|v| v.as_str())
            .map(sanitize_notice_text)
            .unwrap_or_default();
        if !affects.is_empty() && !message.is_empty() {
            clean_notices.push(UpdateNotice { affects, message });
        }
    }
    let saved = clean_notices.clone();
    let _ = store.update(|s| {
        s.update_notices = saved;
        Ok(())
    });
    clean_notices
}

pub async fn fetch_release_info(
    http: &Client,
    base_update_url: &str,
    target_tag: Option<&str>,
) -> Result<ReleaseInfo> {
    let urls = build_release_api_urls(base_update_url, target_tag)?;
    let mut last_not_found = false;
    for (idx, url) in urls.iter().enumerate() {
        let resp = github_get(http, url, true)
            .await
            .with_context(|| format!("Failed querying release endpoint '{url}'"))?;
        if resp.status() == StatusCode::NOT_FOUND && idx + 1 < urls.len() {
            last_not_found = true;
            continue;
        }
        if resp.status() == StatusCode::NOT_FOUND {
            if let Some(tag) = target_tag {
                bail!("Release tag '{tag}' was not found on GitHub Releases");
            }
            bail!("No published release found at '{url}' (HTTP 404)");
        }
        let status = resp.status();
        if !status.is_success() {
            let hint = if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS
            {
                " (GitHub API rate limit reached; set GITHUB_TOKEN or try `colab update --winget`)"
            } else {
                ""
            };
            bail!("Release lookup at '{url}' returned HTTP {status}{hint}");
        }
        let body: Value = resp
            .json()
            .await
            .context("Invalid JSON returned by release endpoint")?;
        return parse_release_json(&body);
    }
    if last_not_found {
        bail!("Requested release tag was not found");
    }
    bail!("No release endpoint URLs available")
}

async fn resolve_expected_sha256(http: &Client, release: &ReleaseInfo) -> Result<String> {
    if let Some(sha_url) = &release.sha256_download_url {
        let resp = github_get(http, sha_url, false)
            .await
            .with_context(|| format!("Failed downloading checksum '{}'", release.exe_asset_name))?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "Checksum download for '{}' failed with HTTP {status}",
                release.exe_asset_name
            );
        }
        let bytes = resp
            .bytes()
            .await
            .context("Failed reading SHA-256 checksum response")?;
        if bytes.len() > MAX_CHECKSUM_BYTES {
            bail!("Checksum file exceeded {} bytes", MAX_CHECKSUM_BYTES);
        }
        let text = String::from_utf8_lossy(&bytes);
        let parsed = parse_sha256_checksum(&text, &release.exe_asset_name)?;
        if let Some(inline) = &release.inline_sha256 {
            if !inline.eq_ignore_ascii_case(&parsed) {
                bail!(
                    "Checksum mismatch between release metadata ({inline}) and {}.sha256 ({parsed})",
                    release.exe_asset_name
                );
            }
        }
        return Ok(parsed);
    }

    if let Some(inline) = &release.inline_sha256 {
        return Ok(inline.clone());
    }

    bail!(
        "Release '{}' does not provide a SHA-256 checksum asset ('{}.sha256'); refusing unverified update",
        release.tag_name,
        release.exe_asset_name
    );
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        let bytes = stripped.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(stripped);
        }
    }
    path
}

pub fn resolve_install_exe_path(exe: &Path) -> PathBuf {
    let is_link = fs::symlink_metadata(exe)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if is_link {
        if let Ok(real) = fs::canonicalize(exe) {
            return strip_windows_verbatim_prefix(real);
        }
    }
    strip_windows_verbatim_prefix(exe.to_path_buf())
}

pub fn is_winget_managed_path(exe: &Path) -> bool {
    let norm = exe
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    norm.contains("\\microsoft\\winget\\packages\\")
        || norm.contains("\\microsoft\\winget\\links\\")
}

async fn download_verified_binary_to_stage(
    http: &Client,
    release: &ReleaseInfo,
    target_exe: &Path,
    expected_sha256: &str,
) -> Result<PathBuf> {
    let parent = target_exe.parent().ok_or_else(|| {
        anyhow!(
            "Cannot determine parent directory of '{}'",
            target_exe.display()
        )
    })?;
    if !parent.exists() {
        fs::create_dir_all(parent).with_context(|| {
            format!("Cannot create executable directory '{}'", parent.display())
        })?;
    }
    let file_name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("colab.exe");
    let stage_path = parent.join(format!(".{file_name}.update.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&stage_path);

    let result: Result<()> = async {
        let resp = github_get(http, &release.exe_download_url, false)
            .await
            .with_context(|| {
                format!(
                    "Failed starting binary download from '{}'",
                    release.exe_download_url
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "Binary download for '{}' failed with HTTP {status}",
                release.exe_asset_name
            );
        }

        let mut file = File::create(&stage_path).with_context(|| {
            format!(
                "Cannot write staged update in '{}' (check directory permissions or try `colab update --winget`)",
                parent.display()
            )
        })?;

        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        let mut header_prefix: Vec<u8> = Vec::with_capacity(4);
        let mut stream = resp.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.context("Network error while streaming release binary")?;
            if header_prefix.len() < 2 {
                let take = (2 - header_prefix.len()).min(chunk.len());
                header_prefix.extend_from_slice(&chunk[..take]);
            }
            total_bytes = total_bytes.saturating_add(chunk.len() as u64);
            if total_bytes > MAX_BINARY_BYTES {
                bail!("Downloaded binary exceeds maximum allowed size (256 MiB)");
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .context("Failed writing downloaded binary chunk to disk")?;
        }

        if total_bytes < MIN_BINARY_BYTES {
            bail!(
                "Downloaded binary is unexpectedly small ({total_bytes} B); aborting update"
            );
        }

        let requires_pe_magic =
            cfg!(windows) || release.exe_asset_name.to_ascii_lowercase().ends_with(".exe");
        if requires_pe_magic && header_prefix.as_slice() != b"MZ" {
            bail!(
                "Downloaded file for '{}' is not a valid Windows PE executable (missing MZ header)",
                release.exe_asset_name
            );
        }

        if let Some(expected_size) = release.exe_size {
            if expected_size >= MIN_BINARY_BYTES && total_bytes != expected_size {
                bail!(
                    "Downloaded size mismatch: expected {expected_size} B, received {total_bytes} B"
                );
            }
        }

        file.flush()?;
        file.sync_all()?;
        drop(file);

        let actual_sha256 = format!("{:x}", hasher.finalize());
        if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
            bail!(
                "SHA-256 verification failed! Expected {expected_sha256}, computed {actual_sha256}"
            );
        }

        Ok(())
    }
    .await;

    if let Err(err) = result {
        let _ = fs::remove_file(&stage_path);
        return Err(err);
    }

    Ok(stage_path)
}

fn select_backup_exe_path(target_exe: &Path) -> PathBuf {
    let base_name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("colab.exe");
    let parent = target_exe.parent().unwrap_or_else(|| Path::new("."));

    let primary = parent.join(format!("{base_name}.old"));
    if !primary.exists() || fs::remove_file(&primary).is_ok() {
        return primary;
    }

    let pid_candidate = parent.join(format!("{base_name}.old.{}", std::process::id()));
    if !pid_candidate.exists() || fs::remove_file(&pid_candidate).is_ok() {
        return pid_candidate;
    }

    for idx in 1..=16 {
        let numbered = parent.join(format!("{base_name}.old.{idx}"));
        if !numbered.exists() || fs::remove_file(&numbered).is_ok() {
            return numbered;
        }
    }
    primary
}

pub fn swap_executable_file(target_exe: &Path, staged_exe: &Path) -> Result<PathBuf> {
    if !staged_exe.is_file() {
        bail!(
            "Staged update binary '{}' does not exist",
            staged_exe.display()
        );
    }
    if !target_exe.exists() {
        fs::rename(staged_exe, target_exe).with_context(|| {
            format!(
                "Failed placing updated binary at '{}'",
                target_exe.display()
            )
        })?;
        return Ok(target_exe.with_extension("exe.old"));
    }

    let backup_exe = select_backup_exe_path(target_exe);
    fs::rename(target_exe, &backup_exe).with_context(|| {
        format!(
            "Failed renaming active executable '{}' -> '{}' (check permissions or run `colab update --winget`)",
            target_exe.display(),
            backup_exe.display()
        )
    })?;

    if let Err(err) = fs::rename(staged_exe, target_exe) {
        let _ = fs::rename(&backup_exe, target_exe);
        let _ = fs::remove_file(staged_exe);
        bail!(
            "Failed activating updated executable at '{}': {err} (previous binary restored)",
            target_exe.display()
        );
    }

    Ok(backup_exe)
}

pub fn sweep_old_backups_next_to(exe: &Path) {
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let default_old = exe.with_file_name(format!("{name}.old"));
    if default_old.is_file() {
        let _ = fs::remove_file(&default_old);
    }
    if let Some(parent) = exe.parent() {
        let prefix = format!("{name}.old.");
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                if let Some(s) = fname.to_str() {
                    if s.starts_with(&prefix)
                        && s[prefix.len()..].chars().all(|c| c.is_ascii_digit())
                        && entry.path().is_file()
                    {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

pub fn cleanup_stale_old_binaries(store: &SettingsStore) {
    if let Ok(cur_exe) = std::env::current_exe() {
        let resolved = resolve_install_exe_path(&cur_exe);
        sweep_old_backups_next_to(&resolved);
    }

    let settings = store.load();
    if let Some(pending) = settings.pending_cleanup_exe.as_deref() {
        let pending_path = Path::new(pending);
        if pending_path.exists() {
            let _ = fs::remove_file(pending_path);
        }
        if !pending_path.exists() {
            let _ = store.update(|s| {
                s.pending_cleanup_exe = None;
                Ok(())
            });
        }
    }
}

pub async fn perform_update(
    http: &Client,
    store: &SettingsStore,
    opts: &UpdateOptions,
) -> Result<UpdateOutcome> {
    let settings = store.load();
    let update_url = effective_update_url(&settings);
    let current_ver = opts
        .current_version_override
        .clone()
        .unwrap_or_else(|| CURRENT_VERSION.to_string());

    let release = fetch_release_info(http, &update_url, opts.target_tag.as_deref()).await?;

    let now = Utc::now();
    if opts.target_tag.is_none() {
        let _ = store.update(|s| {
            s.last_check = Some(now);
            s.latest_version = Some(release.version.clone());
            Ok(())
        });
    }

    let same_version = normalize_version_str(&current_ver) == release.version;
    let update_available = if opts.target_tag.is_some() {
        !same_version
    } else {
        is_remote_newer(&current_ver, &release.version)
    };

    let raw_exe = match &opts.exe_override {
        Some(p) => p.clone(),
        None => std::env::current_exe().context("Could not determine path to running colab.exe")?,
    };
    let target_exe = resolve_install_exe_path(&raw_exe);
    let winget_managed = is_winget_managed_path(&raw_exe) || is_winget_managed_path(&target_exe);

    if opts.check_only || (!update_available && !opts.force) {
        return Ok(UpdateOutcome {
            current_version: current_ver,
            target_version: release.version,
            tag_name: release.tag_name,
            html_url: release.html_url,
            update_available,
            updated: false,
            check_only: opts.check_only,
            verified_sha256: None,
            executable_path: Some(target_exe.display().to_string()),
            backup_path: None,
            winget_managed,
        });
    }

    let expected_sha256 = resolve_expected_sha256(http, &release).await?;
    let staged_exe =
        download_verified_binary_to_stage(http, &release, &target_exe, &expected_sha256).await?;
    let backup_exe = swap_executable_file(&target_exe, &staged_exe)?;

    let backup_str = backup_exe.display().to_string();
    let _ = store.update(|s| {
        s.pending_cleanup_exe = Some(backup_str.clone());
        Ok(())
    });

    Ok(UpdateOutcome {
        current_version: current_ver,
        target_version: release.version,
        tag_name: release.tag_name,
        html_url: release.html_url,
        update_available,
        updated: true,
        check_only: false,
        verified_sha256: Some(expected_sha256),
        executable_path: Some(target_exe.display().to_string()),
        backup_path: Some(backup_str),
        winget_managed,
    })
}

pub fn run_winget_upgrade() -> Result<i32> {
    let status = Command::new("winget")
        .args([
            "upgrade",
            "--id",
            WINGET_PACKAGE_ID,
            "--exact",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ])
        .status()
        .context("Failed launching `winget` (ensure WinGet / App Installer is installed)")?;
    Ok(status.code().unwrap_or(1))
}

pub async fn apply_verified_release_in_place(
    dl_http: &Client,
    store: &SettingsStore,
    release: &ReleaseInfo,
    target_exe: &Path,
) -> Result<PathBuf> {
    let sha = resolve_expected_sha256(dl_http, release).await?;
    let staged = download_verified_binary_to_stage(dl_http, release, target_exe, &sha).await?;
    let backup = swap_executable_file(target_exe, &staged)?;
    let _ = store.update(|s| {
        s.pending_cleanup_exe = Some(backup.display().to_string());
        Ok(())
    });
    Ok(backup)
}

pub async fn maybe_run_background_update(store: &SettingsStore) {
    cleanup_stale_old_binaries(store);

    let settings = store.load();
    let (auto_enabled, _) = effective_auto_update(&settings);
    let (check_enabled, _) = effective_update_check(&settings);
    if !auto_enabled && !check_enabled {
        return;
    }

    let now = Utc::now();
    if !is_check_due(&settings, now) {
        return;
    }

    let Some(_update_lock) = store.try_acquire_update_lock() else {
        return;
    };

    let Ok(check_http) = Client::builder()
        .user_agent(UPDATE_USER_AGENT)
        .connect_timeout(StdDuration::from_millis(BG_CHECK_TIMEOUT_MS))
        .timeout(StdDuration::from_millis(BG_CHECK_TIMEOUT_MS))
        .build()
    else {
        return;
    };

    let update_url = effective_update_url(&settings);
    let Ok(release) = fetch_release_info(&check_http, &update_url, None).await else {
        let backoff_ts = failure_backoff_timestamp(now);
        let _ = store.update(|s| {
            s.last_check = Some(backoff_ts);
            Ok(())
        });
        return;
    };

    let _ = store.update(|s| {
        s.last_check = Some(now);
        s.latest_version = Some(release.version.clone());
        Ok(())
    });

    if check_enabled {
        let notices = refresh_remote_notices(&check_http, store).await;
        if io::stderr().is_terminal() {
            for n in &notices {
                if notice_affects_version(&n.affects, CURRENT_VERSION) {
                    eprintln!("[colab] Notice: {}", n.message);
                }
            }
        }
    }

    if !is_remote_newer(CURRENT_VERSION, &release.version) {
        return;
    }

    if auto_enabled {
        let Ok(raw_exe) = std::env::current_exe() else {
            return;
        };
        // Resolve WinGet Links\colab.exe symlinks to the underlying portable package binary
        // so auto-updates track GitHub Releases directly without waiting on WinGet catalog queues.
        let target_exe = resolve_install_exe_path(&raw_exe);

        let Ok(dl_http) = Client::builder()
            .user_agent(UPDATE_USER_AGENT)
            .connect_timeout(StdDuration::from_millis(BG_CHECK_TIMEOUT_MS))
            .timeout(StdDuration::from_secs(BG_DOWNLOAD_TIMEOUT_SECS))
            .build()
        else {
            return;
        };

        match apply_verified_release_in_place(&dl_http, store, &release, &target_exe).await {
            Ok(_) => {
                eprintln!(
                    "[colab] Auto-updated colab v{CURRENT_VERSION} -> v{} (SHA-256 verified from GitHub Releases; active on next run).",
                    release.version
                );
            }
            Err(err) => {
                if io::stderr().is_terminal() {
                    eprintln!(
                        "[colab] Auto-update to v{} skipped ({err}); run 'colab update' manually.",
                        release.version
                    );
                }
            }
        }
    } else if check_enabled && io::stderr().is_terminal() {
        eprintln!(
            "[colab] Update available: v{CURRENT_VERSION} -> v{} (run 'colab update' or 'colab update auto on').",
            release.version
        );
    }
}

pub fn format_status_human(snap: &UpdateStatusSnapshot) -> String {
    let auto_note = match snap.auto_update_env_override {
        Some(v) => format!(
            "{} (env COLAB_AUTO_UPDATE override; saved: {})",
            if v { "on" } else { "off" },
            if snap.auto_update_saved { "on" } else { "off" }
        ),
        None => (if snap.auto_update { "on" } else { "off" }).to_string(),
    };
    let check_note = match snap.update_check_env_override {
        Some(v) => format!(
            "{} (env COLAB_UPDATE_CHECK override; saved: {})",
            if v { "on" } else { "off" },
            if snap.enable_update_check_saved {
                "on"
            } else {
                "off"
            }
        ),
        None => format!(
            "{} (every {AUTO_CHECK_INTERVAL_HOURS}h)",
            if snap.enable_update_check {
                "on"
            } else {
                "off"
            }
        ),
    };
    let latest_note = snap
        .latest_version
        .as_deref()
        .map(|v| format!("v{}", normalize_version_str(v)))
        .unwrap_or_else(|| "<not checked yet>".to_string());
    let last_note = snap.last_check.as_deref().unwrap_or("<never>");
    let exe_note = match snap.executable_path.as_deref() {
        Some(p) if snap.winget_managed => {
            format!("{p} (WinGet portable; updates directly from GitHub Releases)")
        }
        Some(p) => p.to_string(),
        None => "<unknown>".to_string(),
    };

    format!(
        "[colab] Update & Auto-Update Status:\n\
         \x20 Current version:  v{}\n\
         \x20 Cached latest:    {latest_note} (last check: {last_note})\n\
         \x20 Auto-update:      {auto_note}\n\
         \x20 Background check: {check_note}\n\
         \x20 Binary path:      {exe_note}\n\
         \x20 Settings file:    {}",
        snap.current_version, snap.settings_path
    )
}

pub fn format_outcome_human(out: &UpdateOutcome) -> String {
    if out.check_only {
        if out.update_available {
            format!(
                "[colab] Update available: v{} -> v{} ({})\n[colab] Run 'colab update' to install, or 'colab update auto on' to enable automatic updates.",
                out.current_version, out.target_version, out.html_url
            )
        } else {
            format!(
                "[colab] colab v{} is up to date (latest: v{}).",
                out.current_version, out.target_version
            )
        }
    } else if out.updated {
        let sha_short = out
            .verified_sha256
            .as_deref()
            .map(|h| &h[..12.min(h.len())])
            .unwrap_or("ok");
        let winget_line = if out.winget_managed {
            "\n  WinGet: Updated portable binary directly from GitHub Releases (ahead of WinGet catalog sync)."
        } else {
            ""
        };
        format!(
            "[colab] Updated colab v{} -> v{} (SHA-256 {}... verified).\n\
             \x20 Binary: {}\n\
             \x20 Note:   Active immediately for your next `colab` command.{winget_line}",
            out.current_version,
            out.target_version,
            sha_short,
            out.executable_path.as_deref().unwrap_or("colab.exe")
        )
    } else {
        format!(
            "[colab] colab v{} is already up to date (pass `--force` to reinstall v{}).",
            out.current_version, out.target_version
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatUpdateCommand {
    Help,
    Status,
    CheckNow,
    SetAuto {
        mode: Option<bool>,
    },
    SetCheck {
        mode: Option<bool>,
    },
    InstallNow {
        force: bool,
        target_tag: Option<String>,
    },
    Winget,
}

fn parse_mode_word(tok: &str) -> Option<Option<bool>> {
    match tok.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(Some(true)),
        "off" | "false" | "0" => Some(Some(false)),
        "toggle" => Some(None),
        _ => None,
    }
}

impl ChatUpdateCommand {
    pub fn parse(line: &str) -> Option<Result<Self>> {
        let trimmed = line.trim();
        let mut parts = trimmed.split_whitespace();
        let head = parts.next()?;
        if !head.eq_ignore_ascii_case("/update") {
            return None;
        }
        let tokens: Vec<&str> = parts
            .filter(|t| !t.eq_ignore_ascii_case("--save") && !t.eq_ignore_ascii_case("-s"))
            .collect();

        if tokens.is_empty() {
            return Some(Ok(Self::Status));
        }

        let sub = tokens[0].to_ascii_lowercase();
        match sub.as_str() {
            "help" | "-h" | "--help" | "?" => Some(Ok(Self::Help)),
            "status" => {
                if tokens.len() == 1 {
                    Some(Ok(Self::Status))
                } else {
                    Some(Err(anyhow!("Usage: /update status")))
                }
            }
            "on" | "off" => {
                if tokens.len() == 1 {
                    Some(Ok(Self::SetAuto {
                        mode: Some(sub == "on"),
                    }))
                } else {
                    Some(Err(anyhow!("Usage: /update auto [on|off|toggle]")))
                }
            }
            "auto" => match tokens.len() {
                1 => Some(Ok(Self::Status)),
                2 => match parse_mode_word(tokens[1]) {
                    Some(mode) => Some(Ok(Self::SetAuto { mode })),
                    None => Some(Err(anyhow!(
                        "Usage: /update auto [on|off|toggle] (unexpected '{}')",
                        tokens[1]
                    ))),
                },
                _ => Some(Err(anyhow!("Usage: /update auto [on|off|toggle]"))),
            },
            "check" => match tokens.len() {
                1 => Some(Ok(Self::CheckNow)),
                2 => match parse_mode_word(tokens[1]) {
                    Some(mode) => Some(Ok(Self::SetCheck { mode })),
                    None => Some(Err(anyhow!(
                        "Usage: /update check [on|off|toggle] (unexpected '{}')",
                        tokens[1]
                    ))),
                },
                _ => Some(Err(anyhow!("Usage: /update check [on|off|toggle]"))),
            },
            "now" | "install" | "upgrade" | "apply" => {
                let mut force = false;
                let mut target_tag: Option<String> = None;
                let mut idx = 1usize;
                while idx < tokens.len() {
                    match tokens[idx].to_ascii_lowercase().as_str() {
                        "--force" | "-f" => {
                            force = true;
                            idx += 1;
                        }
                        "--target" => {
                            let Some(val) = tokens.get(idx + 1) else {
                                return Some(Err(anyhow!(
                                    "Usage: /update now [--force] [--target <tag>]"
                                )));
                            };
                            target_tag = Some((*val).to_string());
                            idx += 2;
                        }
                        other if other.starts_with("--target=") => {
                            let val = &tokens[idx]["--target=".len()..];
                            if val.is_empty() {
                                return Some(Err(anyhow!(
                                    "Usage: /update now [--force] [--target <tag>]"
                                )));
                            }
                            target_tag = Some(val.to_string());
                            idx += 1;
                        }
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /update now [--force] [--target <tag>] (unexpected '{other}')"
                            )));
                        }
                    }
                }
                Some(Ok(Self::InstallNow { force, target_tag }))
            }
            "winget" | "--winget" => {
                if tokens.len() == 1 {
                    Some(Ok(Self::Winget))
                } else {
                    Some(Err(anyhow!("Usage: /update winget")))
                }
            }
            other => Some(Err(anyhow!(
                "Unknown /update subcommand '{other}'. Run `/update help` for options."
            ))),
        }
    }
}

pub fn format_chat_update_help() -> &'static str {
    "[update] Self-Update & Persistent Auto-Update Controls:\n\
     \x20 /update [status]                 Show current version, auto-update toggle, last check, and binary path\n\
     \x20 /update check                    Query GitHub Releases live to see if a newer binary is available\n\
     \x20 /update now [--force]            Download, verify SHA-256, and self-swap colab.exe in place\n\
     \x20 /update auto <on|off|toggle>     Enable or disable persistent background auto-updates in settings.json\n\
     \x20 /update check <on|off|toggle>    Enable or disable periodic 6h background update notices\n\
     \x20 /update winget                   Upgrade via `winget upgrade --id dedsecorg.ColabCli`"
}

pub async fn execute_chat_update_command(cmd: ChatUpdateCommand, store: &SettingsStore) -> String {
    match cmd {
        ChatUpdateCommand::Help => format_chat_update_help().to_string(),
        ChatUpdateCommand::Status => format_status_human(&snapshot_status(store)),
        ChatUpdateCommand::SetAuto { mode } => match set_auto_update(store, mode) {
            Ok((_, enabled)) => format!(
                "[update] Persistent automatic updates -> '{}' (saved to {}).",
                if enabled { "on" } else { "off" },
                store.path().display()
            ),
            Err(e) => format!("[update] Failed saving auto_update setting: {e}"),
        },
        ChatUpdateCommand::SetCheck { mode } => match set_update_check(store, mode) {
            Ok((_, enabled)) => format!(
                "[update] Periodic background update checks -> '{}' (saved to {}).",
                if enabled { "on" } else { "off" },
                store.path().display()
            ),
            Err(e) => format!("[update] Failed saving enable_update_check setting: {e}"),
        },
        ChatUpdateCommand::CheckNow => {
            let Ok(http) = Client::builder()
                .user_agent(UPDATE_USER_AGENT)
                .timeout(StdDuration::from_secs(10))
                .build()
            else {
                return "[update] Failed initializing HTTP client.".to_string();
            };
            let opts = UpdateOptions {
                check_only: true,
                ..Default::default()
            };
            match perform_update(&http, store, &opts).await {
                Ok(out) => format_outcome_human(&out),
                Err(e) => format!("[update] Release check failed: {e}"),
            }
        }
        ChatUpdateCommand::InstallNow { force, target_tag } => {
            let Ok(http) = Client::builder()
                .user_agent(UPDATE_USER_AGENT)
                .timeout(StdDuration::from_secs(30))
                .build()
            else {
                return "[update] Failed initializing HTTP client.".to_string();
            };
            let opts = UpdateOptions {
                check_only: false,
                force,
                target_tag,
                ..Default::default()
            };
            match perform_update(&http, store, &opts).await {
                Ok(out) => format_outcome_human(&out),
                Err(e) => format!("[update] Self-update failed: {e}"),
            }
        }
        ChatUpdateCommand::Winget => match run_winget_upgrade() {
            Ok(0) => "[update] WinGet upgrade completed (active on next `colab` run).".to_string(),
            Ok(code) => format!(
                "[update] `winget upgrade` exited with code {code}. Tip: run `/update now` to install the latest SHA-256 verified release directly from GitHub Releases."
            ),
            Err(e) => format!("[update] {e}"),
        },
    }
}

pub fn serialize_status_json(snap: &UpdateStatusSnapshot) -> Value {
    serde_json::to_value(snap).unwrap_or_else(|_| json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DEFAULT_GITHUB_UPDATE_URL;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const HTTP_PREFIX: &str = concat!("http", "://");

    #[test]
    fn semver_ordering_handles_tags_and_prereleases() {
        assert!(is_remote_newer("0.5.3", "v0.5.4"));
        assert!(is_remote_newer("v0.5.3", "0.6.0"));
        assert!(is_remote_newer("0.5.3", "1.0.0"));
        assert!(!is_remote_newer("0.5.3", "v0.5.3"));
        assert!(!is_remote_newer("0.5.4", "0.5.3"));
        assert!(is_remote_newer("0.5.4-rc.1", "0.5.4"));
        assert!(is_remote_newer("0.5.4-rc.1", "0.5.4-rc.2"));
        assert!(is_remote_newer("0.5.4-rc.2", "0.5.4-rc.10"));
        assert!(!is_remote_newer("0.5.4", "0.5.4-rc.1"));
        assert_eq!(
            SemVer::parse("v0.5.3+git.abc").unwrap(),
            SemVer {
                major: 0,
                minor: 5,
                patch: 3,
                pre: None,
            }
        );
    }

    #[test]
    fn checksum_parser_accepts_gnu_powershell_bsd_and_bare_formats() {
        let digest = "a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff00";
        assert_eq!(
            parse_sha256_checksum(&format!("{digest}  colab.exe\n"), "colab.exe").unwrap(),
            digest
        );
        assert_eq!(
            parse_sha256_checksum(
                &format!("{} *dist/colab.exe\r\n", digest.to_uppercase()),
                "colab.exe"
            )
            .unwrap(),
            digest
        );
        assert_eq!(
            parse_sha256_checksum(&format!("SHA256 (colab.exe) = {digest}"), "colab.exe").unwrap(),
            digest
        );
        assert_eq!(
            parse_sha256_checksum(&format!("  {digest}  \n"), "colab.exe").unwrap(),
            digest
        );
        assert!(parse_sha256_checksum("not-a-valid-sha256  colab.exe", "colab.exe").is_err());
        assert!(parse_sha256_checksum(
            &format!("SHA256 (colab.exe) = {digest}"),
            "colab-arm64.exe"
        )
        .is_err());
        let other_digest = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        assert!(
            parse_sha256_checksum(
                &format!("{digest}  colab.exe\n{other_digest}\n"),
                "colab-arm64.exe"
            )
            .is_err(),
            "named manifest must never fall back to an unnamed digest"
        );
        assert!(
            parse_sha256_checksum(&format!("{digest}\n{other_digest}\n"), "colab.exe").is_err(),
            "multiple bare digests must fail closed"
        );
        assert!(!is_remote_newer("0.5.5", "notices"));
        assert!(build_release_api_urls("http://evil.example.com/releases/latest", None).is_err());
        assert!(build_release_api_urls("https://evil.example.com/releases/latest", None).is_err());
        assert!(build_release_api_urls(
            "https://user:token@api.github.com/repos/dedsecorg/colab-cli-rs/releases/latest",
            None
        )
        .is_err());
    }

    #[test]
    fn release_api_urls_resolve_latest_and_specific_tags() {
        let root = format!("{HTTP_PREFIX}127.0.0.1:9999/repos/demo/cli");
        let base = format!("{root}/releases/latest");
        assert_eq!(
            build_release_api_urls(&base, None).unwrap(),
            vec![base.clone()]
        );
        assert_eq!(
            build_release_api_urls(&base, Some("0.5.3")).unwrap(),
            vec![
                format!("{root}/releases/tags/v0.5.3"),
                format!("{root}/releases/tags/0.5.3"),
            ]
        );
        assert_eq!(
            build_release_api_urls(&base, Some("v0.5.4")).unwrap(),
            vec![
                format!("{root}/releases/tags/v0.5.4"),
                format!("{root}/releases/tags/0.5.4"),
            ]
        );
        assert!(build_release_api_urls(&base, Some("../evil")).is_err());
    }

    #[test]
    fn settings_migrate_legacy_pypi_url_and_persist_toggles() {
        let legacy_pypi = concat!(
            "https",
            "://",
            "pypi",
            ".",
            "org/pypi/google-colab-cli/json"
        );
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        fs::write(
            &settings_path,
            format!(r#"{{"update_url":"{legacy_pypi}","enable_update_check":true}}"#),
        )
        .unwrap();

        let store = SettingsStore::with_path(settings_path).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.update_url, DEFAULT_GITHUB_UPDATE_URL);
        assert!(!loaded.auto_update);
        assert!(loaded.enable_update_check);

        // Toggle auto-update on, off, and via toggle (None)
        let (_, enabled) = set_auto_update(&store, Some(true)).unwrap();
        assert!(enabled);
        assert!(store.load().auto_update);

        let (_, enabled) = set_auto_update(&store, None).unwrap();
        assert!(!enabled);
        assert!(!store.load().auto_update);

        // Turning auto-update on also re-enables update checks if previously disabled
        let _ = set_update_check(&store, Some(false)).unwrap();
        assert!(!store.load().enable_update_check);
        let (_, enabled) = set_auto_update(&store, Some(true)).unwrap();
        assert!(enabled);
        let reloaded = store.load();
        assert!(reloaded.auto_update);
        assert!(reloaded.enable_update_check);
    }

    #[test]
    fn chat_update_slash_commands_parse_all_variants() {
        assert_eq!(
            ChatUpdateCommand::parse("/update").unwrap().unwrap(),
            ChatUpdateCommand::Status
        );
        assert_eq!(
            ChatUpdateCommand::parse("/update status").unwrap().unwrap(),
            ChatUpdateCommand::Status
        );
        assert_eq!(
            ChatUpdateCommand::parse("/update check").unwrap().unwrap(),
            ChatUpdateCommand::CheckNow
        );
        assert_eq!(
            ChatUpdateCommand::parse("/update auto on --save")
                .unwrap()
                .unwrap(),
            ChatUpdateCommand::SetAuto { mode: Some(true) }
        );
        assert_eq!(
            ChatUpdateCommand::parse("/update auto off")
                .unwrap()
                .unwrap(),
            ChatUpdateCommand::SetAuto { mode: Some(false) }
        );
        assert_eq!(
            ChatUpdateCommand::parse("/update auto toggle")
                .unwrap()
                .unwrap(),
            ChatUpdateCommand::SetAuto { mode: None }
        );
        assert_eq!(
            ChatUpdateCommand::parse("/update check off")
                .unwrap()
                .unwrap(),
            ChatUpdateCommand::SetCheck { mode: Some(false) }
        );
        assert_eq!(
            ChatUpdateCommand::parse("/update now --force --target v0.5.3")
                .unwrap()
                .unwrap(),
            ChatUpdateCommand::InstallNow {
                force: true,
                target_tag: Some("v0.5.3".to_string()),
            }
        );
        assert!(ChatUpdateCommand::parse("/other").is_none());
        assert!(ChatUpdateCommand::parse("/update bogus").unwrap().is_err());
    }

    fn build_mock_pe_payload(marker: &[u8]) -> (Vec<u8>, String) {
        let mut buf = vec![0x90u8; 66 * 1024];
        buf[0] = b'M';
        buf[1] = b'Z';
        buf[2..2 + marker.len()].copy_from_slice(marker);
        let mut hasher = Sha256::new();
        hasher.update(&buf);
        let sha = format!("{:x}", hasher.finalize());
        (buf, sha)
    }

    async fn spawn_mock_release_server(
        tag: &str,
        exe_bytes: Vec<u8>,
        reported_sha: String,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("{HTTP_PREFIX}{addr}");
        let tag_owned = tag.to_string();
        let server_base = base_url.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let exe_clone = exe_bytes.clone();
                let sha_clone = reported_sha.clone();
                let tag_c = tag_owned.clone();
                let base_c = server_base.clone();

                tokio::spawn(async move {
                    let mut req_buf = vec![0u8; 4096];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    let req_line = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req_line
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    let (status, content_type, body): (&str, &str, Vec<u8>) = if path
                        == "/releases/latest"
                        || path.starts_with("/releases/tags/")
                    {
                        let payload = json!({
                                "tag_name": tag_c,
                                "html_url": format!("{base_c}/html/{tag_c}"),
                                "published_at": "2026-12-16T10:00:00Z",
                                "assets": [
                                    {
                                        "name": "colab.exe",
                                        "browser_download_url": format!("{base_c}/download/colab.exe"),
                                        "size": exe_clone.len(),
                                    },
                                    {
                                        "name": "colab.exe.sha256",
                                        "browser_download_url": format!("{base_c}/download/colab.exe.sha256"),
                                        "size": 77,
                                    },
                                    {
                                        "name": "colab-arm64.exe",
                                        "browser_download_url": format!("{base_c}/download/colab-arm64.exe"),
                                        "size": exe_clone.len(),
                                    },
                                    {
                                        "name": "colab-arm64.exe.sha256",
                                        "browser_download_url": format!("{base_c}/download/colab-arm64.exe.sha256"),
                                        "size": 83,
                                    }
                                ]
                            })
                            .to_string();
                        ("200 OK", "application/json", payload.into_bytes())
                    } else if path == "/download/colab.exe.sha256" {
                        (
                            "200 OK",
                            "text/plain",
                            format!("{sha_clone}  colab.exe\n").into_bytes(),
                        )
                    } else if path == "/download/colab-arm64.exe.sha256" {
                        (
                            "200 OK",
                            "text/plain",
                            format!("{sha_clone}  colab-arm64.exe\n").into_bytes(),
                        )
                    } else if path == "/download/colab.exe" || path == "/download/colab-arm64.exe" {
                        ("200 OK", "application/octet-stream", exe_clone)
                    } else {
                        ("404 Not Found", "text/plain", b"not found".to_vec())
                    };

                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        format!("{base_url}/releases/latest")
    }

    #[tokio::test]
    async fn end_to_end_verified_self_update_swaps_binary_and_cleans_backup() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join("colab.exe");
        let old_bytes = b"MZ-old-v0.5.3-binary".to_vec();
        fs::write(&exe_path, &old_bytes).unwrap();

        let (new_pe, new_sha) = build_mock_pe_payload(b"NEW-V0.5.4");
        let mock_url = spawn_mock_release_server("v0.5.4", new_pe.clone(), new_sha.clone()).await;

        let store = SettingsStore::with_path(dir.path().join("settings.json")).unwrap();
        store
            .update(|s| {
                s.update_url = mock_url;
                Ok(())
            })
            .unwrap();

        let http = Client::new();
        let outcome = perform_update(
            &http,
            &store,
            &UpdateOptions {
                check_only: false,
                force: false,
                target_tag: None,
                current_version_override: Some("0.5.3".to_string()),
                exe_override: Some(exe_path.clone()),
            },
        )
        .await
        .unwrap();

        assert!(outcome.update_available);
        assert!(outcome.updated);
        assert_eq!(outcome.target_version, "0.5.4");
        assert_eq!(outcome.verified_sha256.as_deref(), Some(new_sha.as_str()));
        assert_eq!(fs::read(&exe_path).unwrap(), new_pe);

        let backup_path = dir.path().join("colab.exe.old");
        assert!(backup_path.is_file());
        assert_eq!(fs::read(&backup_path).unwrap(), old_bytes);
        assert_eq!(store.load().latest_version.as_deref(), Some("0.5.4"));
        assert!(store.load().pending_cleanup_exe.is_some());

        cleanup_stale_old_binaries(&store);
        assert!(!backup_path.exists());
        assert!(store.load().pending_cleanup_exe.is_none());
    }

    #[tokio::test]
    async fn tampered_sha256_is_rejected_without_touching_existing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join("colab.exe");
        let original = b"MZ-intact-original-exe".to_vec();
        fs::write(&exe_path, &original).unwrap();

        let (new_pe, _real_sha) = build_mock_pe_payload(b"TAMPERED");
        let wrong_sha =
            "0000000000000000000000000000000000000000000000000000000000000000".to_string();
        let mock_url = spawn_mock_release_server("v0.5.4", new_pe, wrong_sha).await;

        let store = SettingsStore::with_path(dir.path().join("settings.json")).unwrap();
        store
            .update(|s| {
                s.update_url = mock_url;
                Ok(())
            })
            .unwrap();

        let http = Client::new();
        let err = perform_update(
            &http,
            &store,
            &UpdateOptions {
                check_only: false,
                force: false,
                target_tag: None,
                current_version_override: Some("0.5.3".to_string()),
                exe_override: Some(exe_path.clone()),
            },
        )
        .await
        .expect_err("tampered checksum must fail");

        assert!(err.to_string().contains("SHA-256 verification failed"));
        assert_eq!(fs::read(&exe_path).unwrap(), original);
        assert!(!dir.path().join("colab.exe.old").exists());
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(!entries.iter().any(|n| n.ends_with(".tmp")));
    }

    #[cfg(windows)]
    #[test]
    fn locked_old_backup_falls_back_to_pid_backup_on_windows() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target_exe = dir.path().join("colab.exe");
        let locked_old = dir.path().join("colab.exe.old");
        let staged_exe = dir.path().join("colab.exe.staged");

        fs::write(&target_exe, b"MZ-active-v1").unwrap();
        fs::write(&locked_old, b"MZ-still-running-v0").unwrap();
        fs::write(&staged_exe, b"MZ-new-v2").unwrap();

        let _guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_old)
            .unwrap();

        let used_backup = swap_executable_file(&target_exe, &staged_exe).unwrap();
        assert_ne!(used_backup, locked_old);
        assert_eq!(fs::read(&target_exe).unwrap(), b"MZ-new-v2");
        assert_eq!(fs::read(&used_backup).unwrap(), b"MZ-active-v1");
    }

    #[test]
    fn winget_path_detection_and_numbered_backup_sweep_work() {
        assert!(is_winget_managed_path(Path::new(
            r"C:\Users\wf\AppData\Local\Microsoft\WinGet\Packages\dedsecorg.ColabCli_Microsoft.Winget.Source_8wekyb3d8bbwe\colab.exe"
        )));
        assert!(is_winget_managed_path(Path::new(
            r"C:\Users\wf\AppData\Local\Microsoft\WinGet\Links\colab.exe"
        )));
        assert!(!is_winget_managed_path(Path::new(
            r"C:\Users\wf\.local\bin\colab.exe"
        )));

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("colab.exe");
        let old0 = dir.path().join("colab.exe.old");
        let old1 = dir.path().join("colab.exe.old.4242");
        let keep = dir.path().join("colab.exe.old.notes");
        fs::write(&exe, b"MZ").unwrap();
        fs::write(&old0, b"old0").unwrap();
        fs::write(&old1, b"old1").unwrap();
        fs::write(&keep, b"keep").unwrap();

        sweep_old_backups_next_to(&exe);
        assert!(!old0.exists());
        assert!(!old1.exists());
        assert!(keep.exists());
    }

    #[test]
    fn release_json_selects_arch_specific_binary_and_rejects_wrong_arch_on_arm64() {
        let base = format!("{HTTP_PREFIX}127.0.0.1:9999");
        let dual_release = json!({
            "tag_name": "v0.5.4",
            "html_url": format!("{base}/releases/tag/v0.5.4"),
            "published_at": "2026-12-16T12:00:00Z",
            "assets": [
                {
                    "name": "colab.exe",
                    "browser_download_url": format!("{base}/dl/colab.exe"),
                    "size": 2_500_000,
                },
                {
                    "name": "colab.exe.sha256",
                    "browser_download_url": format!("{base}/dl/colab.exe.sha256"),
                    "size": 77,
                },
                {
                    "name": "colab-arm64.exe",
                    "browser_download_url": format!("{base}/dl/colab-arm64.exe"),
                    "size": 2_400_000,
                },
                {
                    "name": "colab-arm64.exe.sha256",
                    "browser_download_url": format!("{base}/dl/colab-arm64.exe.sha256"),
                    "size": 83,
                }
            ]
        });

        let x64_info = parse_release_json_for_target(&dual_release, "windows", "x86_64").unwrap();
        assert_eq!(x64_info.exe_asset_name, "colab.exe");
        assert_eq!(
            x64_info.sha256_download_url.as_deref(),
            Some(format!("{base}/dl/colab.exe.sha256").as_str())
        );

        let arm64_info =
            parse_release_json_for_target(&dual_release, "windows", "aarch64").unwrap();
        assert_eq!(arm64_info.exe_asset_name, "colab-arm64.exe");
        assert_eq!(
            arm64_info.sha256_download_url.as_deref(),
            Some(format!("{base}/dl/colab-arm64.exe.sha256").as_str())
        );

        let x64_only_release = json!({
            "tag_name": "v0.5.3",
            "assets": [
                {
                    "name": "colab.exe",
                    "browser_download_url": format!("{base}/dl/colab.exe"),
                }
            ]
        });
        let arm64_err = parse_release_json_for_target(&x64_only_release, "windows", "aarch64")
            .expect_err("arm64 updater must not silently install x86_64 colab.exe");
        assert!(arm64_err.to_string().contains("colab-arm64.exe"));
    }

    #[tokio::test]
    async fn winget_portable_install_updates_directly_from_github_releases() {
        let dir = tempfile::tempdir().unwrap();
        let winget_pkg_dir = dir
            .path()
            .join("Microsoft")
            .join("WinGet")
            .join("Packages")
            .join("dedsecorg.ColabCli_Microsoft.Winget.Source_8wekyb3d8bbwe");
        fs::create_dir_all(&winget_pkg_dir).unwrap();
        let exe_path = winget_pkg_dir.join("colab.exe");
        let old_bytes = b"MZ-winget-v0.5.6-binary".to_vec();
        fs::write(&exe_path, &old_bytes).unwrap();
        assert!(is_winget_managed_path(&exe_path));

        let (new_pe, new_sha) = build_mock_pe_payload(b"NEW-V0.5.7-DIRECT");
        let mock_url = spawn_mock_release_server("v0.5.7", new_pe.clone(), new_sha.clone()).await;

        let store = SettingsStore::with_path(dir.path().join("settings.json")).unwrap();
        store
            .update(|s| {
                s.update_url = mock_url.clone();
                s.auto_update = true;
                Ok(())
            })
            .unwrap();

        let http = Client::new();
        let release = fetch_release_info(&http, &mock_url, None).await.unwrap();
        let backup = apply_verified_release_in_place(&http, &store, &release, &exe_path)
            .await
            .unwrap();

        assert_eq!(fs::read(&exe_path).unwrap(), new_pe);
        assert_eq!(fs::read(&backup).unwrap(), old_bytes);
        assert_eq!(
            store.load().pending_cleanup_exe.as_deref(),
            Some(backup.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn failure_backoff_suppresses_immediate_recheck_until_window_elapses() {
        let now = Utc::now();
        let mut s = Settings {
            last_check: Some(super::failure_backoff_timestamp(now)),
            ..Settings::default()
        };
        assert!(!is_check_due(&s, now + Duration::minutes(5)));
        assert!(is_check_due(&s, now + Duration::minutes(31)));
        s.last_check = Some(now);
        assert!(!is_check_due(&s, now + Duration::hours(5)));
    }

    #[tokio::test]
    async fn redirect_hop_to_untrusted_host_fails_closed_and_notices_strip_ansi() {
        assert_eq!(
            sanitize_notice_text("Urgent \x1b[31msecurity\x1b[0m\x1b]0;pwned\x07\nupdate\tnow"),
            "Urgent security update now"
        );
        assert!(notice_affects_version(">=0.5.0, <0.6.0", "0.5.9"));
        assert!(!notice_affects_version(">=0.6.0", "0.5.9"));
        assert!(notice_affects_version("*", "0.5.9"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: https://evil.example.test/colab.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let http = Client::new();
        let url = format!("{HTTP_PREFIX}{addr}/repos/demo/cli/releases/latest");
        let err = fetch_release_info(&http, &url, None).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Untrusted update host 'evil.example.test'"),
            "unexpected redirect error: {msg}"
        );
        let _ = srv.await;
    }
}
