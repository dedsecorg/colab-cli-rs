#![allow(dead_code)]

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;
use std::time::Duration;

pub const SCORE_DEAD_END: u8 = 0;
pub const SCORE_BACKGROUND: u8 = 1;
pub const SCORE_REFERENCE: u8 = 2;
pub const SCORE_CRITICAL: u8 = 3;

const HTTP_SCHEME_PREFIX: &str = concat!("http", "://");
const HTTPS_SCHEME_PREFIX: &str = concat!("https", "://");
const GH_HOST: &str = concat!("github", ".", "com");
const WWW_GH_HOST: &str = concat!("www", ".", "github", ".", "com");
const RAW_GH_HOST: &str = concat!("raw", ".", "githubusercontent", ".", "com");
const GH_API_BASE: &str = concat!("https", "://", "api", ".", "github", ".", "com");
const GH_WEB_BASE: &str = concat!("https", "://", "github", ".", "com");
const DDG_HTML_URL: &str = concat!(
    "https",
    "://",
    "html",
    ".",
    "duckduckgo",
    ".",
    "com",
    "/html/"
);
const DDG_AD_MARKER: &str = concat!("duckduckgo", ".", "com", "/y.js");
const GH_SEARCH_REPOS_URL: &str = concat!(
    "https",
    "://",
    "api",
    ".",
    "github",
    ".",
    "com",
    "/search/repositories"
);
const AUTONOMOUS_TOOL_MAX_BYTES: usize = 24 * 1024;

const CRATES_HOST: &str = concat!("crates", ".", "io");
const WWW_CRATES_HOST: &str = concat!("www", ".", "crates", ".", "io");
const CRATES_API_BASE: &str = concat!("https", "://", "crates", ".", "io", "/api/v1/crates");
const CRATES_WEB_BASE: &str = concat!("https", "://", "crates", ".", "io", "/crates");

const DOCSRS_HOST: &str = concat!("docs", ".", "rs");
const DOCSRS_WEB_BASE: &str = concat!("https", "://", "docs", ".", "rs");

const PYPI_HOST: &str = concat!("pypi", ".", "org");
const WWW_PYPI_HOST: &str = concat!("www", ".", "pypi", ".", "org");
const PYPI_API_BASE: &str = concat!("https", "://", "pypi", ".", "org", "/pypi");
const PYPI_WEB_BASE: &str = concat!("https", "://", "pypi", ".", "org", "/project");

const NPM_WEB_HOST: &str = concat!("npmjs", ".", "com");
const WWW_NPM_WEB_HOST: &str = concat!("www", ".", "npmjs", ".", "com");
const NPM_REG_HOST: &str = concat!("registry", ".", "npmjs", ".", "org");
const NPM_API_BASE: &str = concat!("https", "://", "registry", ".", "npmjs", ".", "org");
const NPM_WEB_BASE: &str = concat!("https", "://", "www", ".", "npmjs", ".", "com", "/package");
const JSDELIVR_NPM_BASE: &str = concat!("https", "://", "cdn", ".", "jsdelivr", ".", "net", "/npm");

const COLAB_USER_AGENT: &str = concat!(
    "colab-cli-rs (",
    "https",
    "://",
    "github",
    ".",
    "com/dedsecorg/colab-cli-rs)"
);

pub fn is_remote_mention_prefix(raw: &str) -> bool {
    let lower = raw.trim().trim_start_matches('@').to_ascii_lowercase();
    lower.starts_with("gh:")
        || lower.starts_with("crate:")
        || lower.starts_with("crates:")
        || lower.starts_with("docs:")
        || lower.starts_with("docsrs:")
        || lower.starts_with("pypi:")
        || lower.starts_with("npm:")
        || lower.starts_with(HTTPS_SCHEME_PREFIX)
        || lower.starts_with(HTTP_SCHEME_PREFIX)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceEntry {
    pub id: String,
    pub canonical_key: String,
    pub url: String,
    pub title: String,
    pub license: Option<String>,
    pub has_code: bool,
    pub score: u8,
    pub note: Option<String>,
}

impl SourceEntry {
    pub fn effective_score(&self) -> u8 {
        let clamped = self.score.min(SCORE_CRITICAL);
        if clamped == SCORE_DEAD_END {
            return SCORE_DEAD_END;
        }
        if self.has_code && requires_license_notice(self.license.as_deref()) {
            clamped.max(SCORE_REFERENCE)
        } else {
            clamped
        }
    }

    pub fn license_label(&self) -> &str {
        self.license.as_deref().unwrap_or("UNSPECIFIED")
    }
}

pub fn requires_license_notice(spdx: Option<&str>) -> bool {
    let Some(raw) = spdx.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let up = raw.to_ascii_uppercase();
    if matches!(
        up.as_str(),
        "NOASSERTION" | "NONE" | "OTHER" | "UNKNOWN" | "UNSPECIFIED" | "UNLICENSED" | "PROPRIETARY"
    ) || up.starts_with("SEE LICENSE")
    {
        return true;
    }
    [
        "GPL", "AGPL", "LGPL", "MPL", "EPL", "CDDL", "EUPL", "CC-BY-SA", "CC-BY-NC",
    ]
    .iter()
    .any(|prefix| up.contains(prefix))
}

#[derive(Debug, Default, Clone)]
pub struct SourceLedger {
    entries: Vec<SourceEntry>,
    by_key: HashMap<String, usize>,
    repo_licenses: HashMap<String, String>,
}

impl SourceLedger {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.by_key.clear();
        self.repo_licenses.clear();
    }

    pub fn restore_entries(&mut self, entries: Vec<SourceEntry>) {
        self.entries.clear();
        self.by_key.clear();
        for (idx, entry) in entries.into_iter().enumerate() {
            self.by_key.insert(entry.canonical_key.clone(), idx);
            self.entries.push(entry);
        }
    }

    pub fn entries(&self) -> &[SourceEntry] {
        &self.entries
    }

    pub fn get_by_key(&self, canonical_key: &str) -> Option<&SourceEntry> {
        self.by_key
            .get(canonical_key)
            .and_then(|&idx| self.entries.get(idx))
    }

    pub fn get_by_id(&self, id: &str) -> Option<&SourceEntry> {
        let norm = normalize_source_id(id)?;
        self.entries.iter().find(|e| e.id == norm)
    }

    pub fn cached_repo_license(&self, owner: &str, repo: &str) -> Option<String> {
        let key = format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        );
        self.repo_licenses.get(&key).cloned()
    }

    pub fn cache_repo_license(&mut self, owner: &str, repo: &str, spdx: &str) {
        let key = format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        );
        self.repo_licenses.insert(key, spdx.to_string());
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        canonical_key: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
        license: Option<String>,
        has_code: bool,
        default_score: u8,
        note: Option<String>,
    ) -> SourceEntry {
        let key = canonical_key.into();
        let clamped = default_score.min(SCORE_CRITICAL);
        if let Some(&idx) = self.by_key.get(&key) {
            let entry = &mut self.entries[idx];
            entry.has_code |= has_code;
            if entry.license.is_none() && license.is_some() {
                entry.license = license;
            }
            if clamped > entry.score && entry.score != SCORE_DEAD_END {
                entry.score = clamped;
            }
            if let Some(n) = note.filter(|s| !s.trim().is_empty()) {
                entry.note = Some(n);
            }
            return entry.clone();
        }

        let id = format!("S{}", self.entries.len() + 1);
        let entry = SourceEntry {
            id,
            canonical_key: key.clone(),
            url: url.into(),
            title: title.into(),
            license,
            has_code,
            score: clamped,
            note: note.filter(|s| !s.trim().is_empty()),
        };
        let idx = self.entries.len();
        self.entries.push(entry.clone());
        self.by_key.insert(key, idx);
        entry
    }

    pub fn annotate(&mut self, id: &str, score: u8, note: Option<String>) -> Result<SourceEntry> {
        let norm = normalize_source_id(id)
            .ok_or_else(|| anyhow!("Invalid source ID '{id}'. Expected S1, S2, ..."))?;
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.id == norm)
            .ok_or_else(|| anyhow!("Source '{norm}' not found in active session ledger."))?;
        entry.score = score.min(SCORE_CRITICAL);
        if let Some(n) = note {
            let trimmed = n.trim();
            entry.note = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        Ok(entry.clone())
    }

    pub fn ingest_inline_markers(&mut self, text: &str) -> usize {
        let mut updated = 0usize;
        let mut rest = text;
        while let Some(open) = rest.find("[S") {
            let after_open = &rest[open + 1..];
            let Some(close) = after_open.find(']') else {
                break;
            };
            let candidate = &after_open[..close];
            if !candidate.contains('\n') {
                if let Some((id_part, rhs)) = candidate.split_once(':') {
                    if let Some(norm_id) = normalize_source_id(id_part.trim()) {
                        let (score_str, note_opt) = match rhs.split_once('|') {
                            Some((s, n)) => (s.trim(), Some(n.trim().to_string())),
                            None => (rhs.trim(), None),
                        };
                        if let Ok(sc) = score_str.parse::<u8>() {
                            if sc <= SCORE_CRITICAL && self.annotate(&norm_id, sc, note_opt).is_ok()
                            {
                                updated += 1;
                            }
                        }
                    }
                }
            }
            rest = &after_open[close + 1..];
        }
        updated
    }

    pub fn format_eviction_breadcrumbs(&self, active_context_blob: &str) -> Option<String> {
        let mut surviving: Vec<&SourceEntry> = self
            .entries
            .iter()
            .filter(|e| {
                e.effective_score() >= SCORE_REFERENCE
                    && !active_context_blob.contains(&format!("--- BEGIN SOURCE [{} ", e.id))
            })
            .collect();

        if surviving.is_empty() {
            return None;
        }

        surviving.sort_by_key(|b| std::cmp::Reverse(b.effective_score()));

        let mut out = String::from(
            "[Retained Source Ledger (raw payloads trimmed from window; preserve attribution & license terms)]:\n",
        );
        for e in surviving {
            let note_part = e
                .note
                .as_deref()
                .map(|n| format!(" — {n}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "- [{} | score {}/3 | license: {}] {} ({}){}\n",
                e.id,
                e.effective_score(),
                e.license_label(),
                e.title,
                e.url,
                note_part
            ));
        }
        Some(out.trim_end().to_string())
    }

    pub fn format_sources_report(&self) -> String {
        if self.entries.is_empty() {
            return "[colab] Source ledger is empty in this session.".to_string();
        }
        let mut out = format!(
            "[colab] Session Source Ledger ({} source(s) in RAM):\n",
            self.entries.len()
        );
        for e in &self.entries {
            let eff = e.effective_score();
            let floor_tag = if eff > e.score {
                " (license-pinned)"
            } else {
                ""
            };
            let note_part = e
                .note
                .as_deref()
                .map(|n| format!(" — \"{n}\""))
                .unwrap_or_default();
            out.push_str(&format!(
                "  [{}] score={}/3{} | license={} | {} -> {}{}\n",
                e.id,
                eff,
                floor_tag,
                e.license_label(),
                e.title,
                e.url,
                note_part
            ));
        }
        out.trim_end().to_string()
    }
}

fn normalize_source_id(raw: &str) -> Option<String> {
    let t = raw.trim();
    let digits = t.strip_prefix('S').or_else(|| t.strip_prefix('s'))?;
    let n: usize = digits.parse().ok()?;
    if n == 0 {
        return None;
    }
    Some(format!("S{n}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubTarget {
    RepoOverview {
        owner: String,
        repo: String,
    },
    FileOrDir {
        owner: String,
        repo: String,
        git_ref: Option<String>,
        path: String,
        line_range: Option<(usize, usize)>,
    },
    IssueOrPr {
        owner: String,
        repo: String,
        number: u64,
    },
    Commit {
        owner: String,
        repo: String,
        sha: String,
    },
}

fn is_safe_gh_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s != "."
        && s != ".."
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_safe_gh_ref(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && !s.contains("..")
        && !s.starts_with('-')
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c, '?' | '#' | '\\' | ' '))
}

fn is_safe_gh_commit_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn sanitize_gh_rel_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, '?' | '#'))
    {
        return None;
    }
    let mut clean = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        clean.push(seg);
    }
    if clean.is_empty() {
        None
    } else {
        Some(clean.join("/"))
    }
}

impl GitHubTarget {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches('@');
        if let Some(rest) = trimmed.strip_prefix("gh:") {
            return Self::parse_shorthand(rest);
        }
        let parsed = Url::parse(trimmed).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let host = parsed.host_str()?;
        if host.eq_ignore_ascii_case(GH_HOST) || host.eq_ignore_ascii_case(WWW_GH_HOST) {
            Self::parse_github_url(&parsed)
        } else if host.eq_ignore_ascii_case(RAW_GH_HOST) {
            Self::parse_raw_github_url(&parsed)
        } else {
            None
        }
    }

    fn parse_shorthand(rest: &str) -> Option<Self> {
        let (path_part, frag) = match rest.split_once('#') {
            Some((p, f)) => (p, Some(f)),
            None => (rest, None),
        };
        let mut segs = path_part.splitn(3, '/');
        let owner = segs.next()?.trim();
        let repo_and_ref = segs.next()?.trim();
        if owner.is_empty() || repo_and_ref.is_empty() {
            return None;
        }
        let subpath = segs.next().unwrap_or("").trim_matches('/');

        let (repo, git_ref) = match repo_and_ref.split_once('@') {
            Some((r, rf)) if !r.is_empty() && !rf.is_empty() => {
                let clean_rf = rf.trim();
                if !is_safe_gh_ref(clean_rf) {
                    return None;
                }
                (r.trim_end_matches(".git"), Some(clean_rf.to_string()))
            }
            Some(_) => return None,
            None => (repo_and_ref.trim_end_matches(".git"), None),
        };
        if !is_safe_gh_ident(owner) || !is_safe_gh_ident(repo) {
            return None;
        }

        if subpath.is_empty() {
            if let Some(f) = frag {
                if let Ok(num) = f.parse::<u64>() {
                    return Some(Self::IssueOrPr {
                        owner: owner.to_string(),
                        repo: repo.to_string(),
                        number: num,
                    });
                }
            }
            if let Some(ref rf) = git_ref {
                if is_safe_gh_commit_sha(rf) {
                    return Some(Self::Commit {
                        owner: owner.to_string(),
                        repo: repo.to_string(),
                        sha: rf.clone(),
                    });
                }
            }
            return Some(Self::RepoOverview {
                owner: owner.to_string(),
                repo: repo.to_string(),
            });
        }

        let clean_path = sanitize_gh_rel_path(subpath)?;
        let line_range = frag.and_then(parse_line_range);
        Some(Self::FileOrDir {
            owner: owner.to_string(),
            repo: repo.to_string(),
            git_ref,
            path: clean_path,
            line_range,
        })
    }

    fn parse_github_url(parsed: &Url) -> Option<Self> {
        let frag = parsed.fragment();
        let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segs.len() < 2 {
            return None;
        }
        let owner = segs[0].to_string();
        let repo = segs[1].trim_end_matches(".git").to_string();
        if !is_safe_gh_ident(&owner) || !is_safe_gh_ident(&repo) {
            return None;
        }

        if segs.len() == 2 {
            return Some(Self::RepoOverview { owner, repo });
        }

        match segs[2] {
            "issues" | "pull" if segs.len() >= 4 => {
                let number = segs[3].parse::<u64>().ok()?;
                Some(Self::IssueOrPr {
                    owner,
                    repo,
                    number,
                })
            }
            "commit" if segs.len() >= 4 => {
                if !is_safe_gh_commit_sha(segs[3]) {
                    return None;
                }
                Some(Self::Commit {
                    owner,
                    repo,
                    sha: segs[3].to_string(),
                })
            }
            "blob" | "tree" if segs.len() >= 4 => {
                if !is_safe_gh_ref(segs[3]) {
                    return None;
                }
                let git_ref = Some(segs[3].to_string());
                let raw_path = if segs.len() > 4 {
                    segs[4..].join("/")
                } else {
                    String::new()
                };
                if raw_path.is_empty() {
                    Some(Self::RepoOverview { owner, repo })
                } else {
                    let path = sanitize_gh_rel_path(&raw_path)?;
                    Some(Self::FileOrDir {
                        owner,
                        repo,
                        git_ref,
                        path,
                        line_range: frag.and_then(parse_line_range),
                    })
                }
            }
            _ => None,
        }
    }

    fn parse_raw_github_url(parsed: &Url) -> Option<Self> {
        let frag = parsed.fragment();
        let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segs.len() < 4 {
            return None;
        }
        let owner = segs[0].to_string();
        let repo = segs[1].to_string();
        if !is_safe_gh_ident(&owner) || !is_safe_gh_ident(&repo) {
            return None;
        }
        let (ref_raw, raw_path) =
            if segs.len() >= 6 && segs[2] == "refs" && matches!(segs[3], "heads" | "tags") {
                (segs[4], segs[5..].join("/"))
            } else {
                (segs[2], segs[3..].join("/"))
            };
        if !is_safe_gh_ref(ref_raw) {
            return None;
        }
        let path = sanitize_gh_rel_path(&raw_path)?;
        Some(Self::FileOrDir {
            owner,
            repo,
            git_ref: Some(ref_raw.to_string()),
            path,
            line_range: frag.and_then(parse_line_range),
        })
    }

    pub fn canonical_key_and_url(&self) -> (String, String) {
        match self {
            Self::RepoOverview { owner, repo } => (
                format!("gh:{owner}/{repo}"),
                format!("{GH_WEB_BASE}/{owner}/{repo}"),
            ),
            Self::FileOrDir {
                owner,
                repo,
                git_ref,
                path,
                line_range,
            } => {
                let ref_seg = git_ref
                    .as_deref()
                    .map(|r| format!("@{r}"))
                    .unwrap_or_default();
                let range_seg = line_range
                    .map(|(s, e)| format!("#L{s}-L{e}"))
                    .unwrap_or_default();
                let web_ref = git_ref.as_deref().unwrap_or("HEAD");
                (
                    format!("gh:{owner}/{repo}{ref_seg}/{path}{range_seg}"),
                    format!("{GH_WEB_BASE}/{owner}/{repo}/blob/{web_ref}/{path}{range_seg}"),
                )
            }
            Self::IssueOrPr {
                owner,
                repo,
                number,
            } => (
                format!("gh:{owner}/{repo}#{number}"),
                format!("{GH_WEB_BASE}/{owner}/{repo}/issues/{number}"),
            ),
            Self::Commit { owner, repo, sha } => (
                format!("gh:{owner}/{repo}@{sha}"),
                format!("{GH_WEB_BASE}/{owner}/{repo}/commit/{sha}"),
            ),
        }
    }
}

pub fn parse_line_range(fragment: &str) -> Option<(usize, usize)> {
    let clean = fragment.trim().trim_start_matches('#');
    if !clean.starts_with('L') && !clean.starts_with('l') {
        return None;
    }
    let (left, right_opt) = match clean.split_once('-') {
        Some((l, r)) => (l, Some(r)),
        None => (clean, None),
    };
    let start: usize = left.trim_start_matches(['L', 'l']).parse().ok()?;
    let end: usize = match right_opt {
        Some(r) => r.trim_start_matches(['L', 'l']).parse().ok()?,
        None => start,
    };
    if start == 0 || end == 0 {
        return None;
    }
    Some((start.min(end), start.max(end)))
}

pub fn slice_lines_numbered(text: &str, range: Option<(usize, usize)>) -> String {
    let Some((start, end)) = range else {
        return text.to_string();
    };
    let mut out = String::new();
    for (idx, line) in text.lines().enumerate() {
        let ln = idx + 1;
        if ln < start {
            continue;
        }
        if ln > end {
            break;
        }
        out.push_str(&format!("{ln:>4} | {line}\n"));
    }
    out.trim_end_matches('\n').to_string()
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let cut = floor_char_boundary(text, max_bytes);
    (
        format!("{}\n\n[... truncated at {} bytes ...]", &text[..cut], cut),
        true,
    )
}

pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || oct[0] == 0
                || (oct[0] == 100 && (oct[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(mapped_v4));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

fn validate_autonomous_url_with(url: &Url, is_forbidden: fn(IpAddr) -> bool) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!(
            "Unsupported URL scheme '{}': only http and https are allowed.",
            url.scheme()
        );
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Autonomous web tool blocked URL containing userinfo credentials.");
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL is missing a valid host."))?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();

    if host == "localhost"
        || host == "metadata"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        bail!("Autonomous web tool blocked local/internal host '{host}'.");
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_forbidden(ip) {
            bail!("Autonomous web tool blocked private/loopback IP '{ip}'.");
        }
    }
    Ok(())
}

pub fn validate_autonomous_url(url: &Url) -> Result<()> {
    validate_autonomous_url_with(url, is_blocked_ip)
}

fn validate_resolved_host_addrs(
    host: &str,
    addrs: &[SocketAddr],
    is_forbidden: fn(IpAddr) -> bool,
) -> Result<()> {
    if addrs.is_empty() {
        bail!("DNS lookup returned no addresses for '{host}'.");
    }
    for addr in addrs {
        if is_forbidden(addr.ip()) {
            bail!(
                "Autonomous web tool blocked host '{host}' resolving to private/loopback IP '{}'.",
                addr.ip()
            );
        }
    }
    Ok(())
}

fn shared_no_redirect_ip_client() -> Option<&'static Client> {
    static IP_CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    IP_CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()
        })
        .as_ref()
}

async fn fetch_autonomous_response_inner<F, Fut>(
    start_url: &Url,
    is_forbidden: fn(IpAddr) -> bool,
    mut resolve_fn: F,
) -> Result<reqwest::Response>
where
    F: FnMut(String, u16) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SocketAddr>>>,
{
    let mut current = start_url.clone();
    for hop in 0..=5 {
        validate_autonomous_url_with(&current, is_forbidden)?;
        let host = current
            .host_str()
            .ok_or_else(|| anyhow!("URL is missing a valid host."))?
            .trim_matches(['[', ']'])
            .to_string();

        let resp = if host.parse::<IpAddr>().is_err() {
            let port = current.port_or_known_default().unwrap_or(443);
            let addrs = resolve_fn(host.clone(), port).await?;
            validate_resolved_host_addrs(&host, &addrs, is_forbidden)?;
            let hop_client = Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(15))
                .pool_max_idle_per_host(0)
                .redirect(reqwest::redirect::Policy::none())
                .resolve_to_addrs(&host, &addrs)
                .build()
                .context("Failed building pinned HTTP client")?;
            hop_client
                .get(current.clone())
                .header("User-Agent", COLAB_USER_AGENT)
                .send()
                .await
                .with_context(|| format!("HTTP GET failed for {current}"))?
        } else if let Some(ip_client) = shared_no_redirect_ip_client() {
            ip_client
                .get(current.clone())
                .header("User-Agent", COLAB_USER_AGENT)
                .send()
                .await
                .with_context(|| format!("HTTP GET failed for {current}"))?
        } else {
            Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(15))
                .pool_max_idle_per_host(0)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("Failed building HTTP client")?
                .get(current.clone())
                .header("User-Agent", COLAB_USER_AGENT)
                .send()
                .await
                .with_context(|| format!("HTTP GET failed for {current}"))?
        };

        if resp.status().is_redirection() {
            if hop >= 5 {
                bail!("too many HTTP redirects (max 5)");
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow!("HTTP redirect ({}) missing Location header", resp.status())
                })?;
            current = current
                .join(loc)
                .with_context(|| format!("Invalid redirect Location '{loc}'"))?;
            continue;
        }
        return Ok(resp);
    }
    bail!("too many HTTP redirects (max 5)")
}

async fn fetch_autonomous_response_pinned(url: &Url) -> Result<reqwest::Response> {
    fetch_autonomous_response_inner(url, is_blocked_ip, |host, port| async move {
        Ok(tokio::net::lookup_host((host.as_str(), port))
            .await
            .with_context(|| format!("DNS lookup failed for '{host}'"))?
            .collect())
    })
    .await
}

fn find_tag_close_gt(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut quote_opened_at = 0usize;
    let mut first_gt_fallback: Option<usize> = None;

    for (idx, &b) in bytes.iter().enumerate().skip(1) {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            } else if b == b'>' && first_gt_fallback.is_none() {
                first_gt_fallback = Some(idx);
            } else if idx.saturating_sub(quote_opened_at) > 512 {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
            quote_opened_at = idx;
        } else if b == b'>' {
            return Some(idx);
        }
    }
    first_gt_fallback
}

pub fn strip_html_preserving_code(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(html.len() / 2);
    let mut i = 0usize;
    let mut pre_depth = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let Some(rel_gt) = find_tag_close_gt(&html[i..]) else {
                break;
            };
            let tag_end = i + rel_gt;
            let inner = lower[i + 1..tag_end].trim();
            let is_closing = inner.starts_with('/');
            let is_self_closing = inner.ends_with('/');
            let tag_name = inner
                .trim_start_matches('/')
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("");

            if !is_closing
                && !is_self_closing
                && matches!(
                    tag_name,
                    "script" | "style" | "svg" | "noscript" | "nav" | "footer"
                )
            {
                let close_pat = format!("</{tag_name}");
                if let Some(close_rel) = lower[tag_end + 1..].find(&close_pat) {
                    let close_start = tag_end + 1 + close_rel;
                    if let Some(close_gt) = find_tag_close_gt(&html[close_start..]) {
                        i = close_start + close_gt + 1;
                        continue;
                    }
                }
                // Unclosed script/style tag: skip opening tag only rather than dropping remainder
                i = tag_end + 1;
                continue;
            }

            if tag_name == "pre" {
                if is_closing {
                    if pre_depth > 0 {
                        pre_depth -= 1;
                        if pre_depth == 0 {
                            out.push_str("\n```\n");
                        }
                    }
                } else if !is_self_closing {
                    if pre_depth == 0 {
                        out.push_str("\n```\n");
                    }
                    pre_depth += 1;
                }
            } else if tag_name == "code" && pre_depth == 0 && !is_self_closing {
                out.push('`');
            } else if !is_closing && matches!(tag_name, "h1" | "h2" | "h3") {
                out.push_str("\n## ");
            } else if !is_closing && tag_name == "li" {
                out.push_str("\n- ");
            } else if matches!(
                tag_name,
                "p" | "div"
                    | "section"
                    | "article"
                    | "tr"
                    | "br"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "li"
            ) {
                out.push('\n');
            }

            i = tag_end + 1;
            continue;
        }

        let next_lt = lower[i..].find('<').map(|o| i + o).unwrap_or(html.len());
        let decoded = decode_html_entities(&html[i..next_lt]);
        if pre_depth > 0 {
            out.push_str(&decoded);
        } else {
            let mut prev_space = out.ends_with([' ', '\n']);
            for ch in decoded.chars() {
                if ch.is_whitespace() {
                    if !prev_space {
                        out.push(' ');
                        prev_space = true;
                    }
                } else {
                    out.push(ch);
                    prev_space = false;
                }
            }
        }
        i = next_lt;
    }

    if pre_depth > 0 {
        out.push_str("\n```\n");
    }

    let mut cleaned = String::with_capacity(out.len());
    let mut blank_run = 0usize;
    let mut inside_fence = false;
    for line in out.lines() {
        let trimmed_start = line.trim_start();
        if trimmed_start.starts_with("```") {
            inside_fence = !inside_fence;
        }
        let t = if inside_fence {
            line.trim_end()
        } else {
            line.trim()
        };
        if t.is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                cleaned.push('\n');
            }
        } else {
            blank_run = 0;
            cleaned.push_str(t);
            cleaned.push('\n');
        }
    }
    cleaned.trim().to_string()
}

fn decode_numeric_codepoint(digits: &str) -> Option<char> {
    let (radix, raw) = if let Some(h) = digits
        .strip_prefix('x')
        .or_else(|| digits.strip_prefix('X'))
    {
        (16, h)
    } else {
        (10, digits)
    };
    if raw.is_empty() || raw.len() > 7 {
        return None;
    }
    let cp = u32::from_str_radix(raw, radix).ok()?;
    if cp == 0 {
        return Some('\u{FFFD}');
    }
    char::from_u32(cp)
}

fn decode_entity_token(entity: &str) -> Option<String> {
    if let Some(digits) = entity.strip_prefix('#') {
        return decode_numeric_codepoint(digits).map(|c| c.to_string());
    }
    let mapped = match entity {
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" | "NBSP" => " ",
        "amp" | "AMP" => "&",
        "ndash" => "–",
        "mdash" => "—",
        "hellip" => "...",
        "copy" | "COPY" => "(c)",
        _ => return None,
    };
    Some(mapped.to_string())
}

fn decode_unterminated_numeric_entity(after_amp: &str) -> Option<(String, usize)> {
    let after_hash = after_amp.strip_prefix('#')?;
    if after_hash.starts_with('x') || after_hash.starts_with('X') {
        let hex_part = &after_hash[1..];
        let len = hex_part
            .bytes()
            .take(7)
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        if len == 0 {
            return None;
        }
        let ch = decode_numeric_codepoint(&after_hash[..1 + len])?;
        Some((ch.to_string(), 2 + len))
    } else {
        let len = after_hash
            .bytes()
            .take(7)
            .take_while(|b| b.is_ascii_digit())
            .count();
        if len == 0 {
            return None;
        }
        let ch = decode_numeric_codepoint(&after_hash[..len])?;
        Some((ch.to_string(), 1 + len))
    }
}

pub fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;

    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];

        let semi_opt = after.as_bytes().iter().take(33).position(|&b| b == b';');

        if let Some(semi) = semi_opt {
            if semi > 0 {
                if let Some(decoded) = decode_entity_token(&after[..semi]) {
                    out.push_str(&decoded);
                    rest = &after[semi + 1..];
                    continue;
                }
            }
        }

        if let Some((decoded_num, consumed)) = decode_unterminated_numeric_entity(after) {
            out.push_str(&decoded_num);
            rest = &after[consumed..];
            continue;
        }

        out.push('&');
        rest = after;
    }

    out.push_str(rest);
    out
}
#[derive(Debug, Clone)]
pub struct FetchedSource {
    pub entry: SourceEntry,
    pub formatted_block: String,
    pub raw_bytes: usize,
    pub short_circuited: bool,
}

fn github_auth_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

const MAX_EXTERNAL_HTML_DOWNLOAD_BYTES: usize = 512 * 1024;

async fn read_response_text_capped(resp: reqwest::Response, max_bytes: usize) -> Result<String> {
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| anyhow!("Network read error: {}", e.without_url()))?;
        let remaining = max_bytes.saturating_sub(buf.len());
        if chunk.len() >= remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn external_http_client(fallback: &Client) -> &Client {
    static EXT_CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    EXT_CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5 {
                        attempt.error("too many HTTP redirects")
                    } else if let Err(e) = validate_autonomous_url(attempt.url()) {
                        attempt.error(e.to_string())
                    } else {
                        attempt.follow()
                    }
                }))
                .build()
                .ok()
        })
        .as_ref()
        .unwrap_or(fallback)
}

async fn gh_get(http: &Client, api_url: &str, accept: &str) -> Result<reqwest::Response> {
    let client = external_http_client(http);
    let mut req = client
        .get(api_url)
        .header("User-Agent", COLAB_USER_AGENT)
        .header("Accept", accept)
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(tok) = github_auth_token() {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("GitHub request failed: {api_url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = read_response_text_capped(resp, 16 * 1024)
            .await
            .unwrap_or_default();
        bail!(
            "GitHub API HTTP {status} on {api_url}: {}",
            body.chars().take(200).collect::<String>()
        );
    }
    Ok(resp)
}

async fn ensure_repo_meta(
    http: &Client,
    ledger: &mut SourceLedger,
    owner: &str,
    repo: &str,
) -> Result<(String, Option<Value>)> {
    if let Some(cached) = ledger.cached_repo_license(owner, repo) {
        return Ok((cached, None));
    }
    let url = format!("{GH_API_BASE}/repos/{owner}/{repo}");
    let val: Value = gh_get(http, &url, "application/vnd.github+json")
        .await?
        .json()
        .await?;
    let spdx = val
        .pointer("/license/spdx_id")
        .and_then(Value::as_str)
        .unwrap_or("UNSPECIFIED")
        .to_string();
    ledger.cache_repo_license(owner, repo, &spdx);
    Ok((spdx, Some(val)))
}

pub async fn fetch_github_target(
    http: &Client,
    target: &GitHubTarget,
    ledger: &mut SourceLedger,
    max_bytes: usize,
    default_score: u8,
    autonomous: bool,
) -> Result<FetchedSource> {
    let (canonical_key, web_url) = target.canonical_key_and_url();
    if autonomous {
        if let Some(prev) = ledger.get_by_key(&canonical_key) {
            if prev.score == SCORE_DEAD_END {
                let msg = format!(
                    "--- BEGIN SOURCE [{} | skipped dead-end] ---\nAlready inspected '{}' earlier (marked score 0/3{}). Skipping duplicate fetch.\n--- END SOURCE [{}] ---",
                    prev.id,
                    prev.url,
                    prev.note
                        .as_deref()
                        .map(|n| format!(": {n}"))
                        .unwrap_or_default(),
                    prev.id
                );
                return Ok(FetchedSource {
                    entry: prev.clone(),
                    raw_bytes: msg.len(),
                    formatted_block: msg,
                    short_circuited: true,
                });
            }
        }
    }

    let (title, spdx, body, has_code) = match target {
        GitHubTarget::RepoOverview { owner, repo } => {
            let (spdx, maybe_meta) = ensure_repo_meta(http, ledger, owner, repo).await?;
            let meta = match maybe_meta {
                Some(m) => m,
                None => {
                    gh_get(
                        http,
                        &format!("{GH_API_BASE}/repos/{owner}/{repo}"),
                        "application/vnd.github+json",
                    )
                    .await?
                    .json()
                    .await?
                }
            };
            let desc = meta
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("(no description)");
            let branch = meta
                .get("default_branch")
                .and_then(Value::as_str)
                .unwrap_or("main");
            let tree_val: Value = gh_get(
                http,
                &format!("{GH_API_BASE}/repos/{owner}/{repo}/contents"),
                "application/vnd.github+json",
            )
            .await?
            .json()
            .await
            .unwrap_or(Value::Null);

            let mut listing = Vec::new();
            if let Some(arr) = tree_val.as_array() {
                for item in arr.iter().take(60) {
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let kind = item.get("type").and_then(Value::as_str).unwrap_or("file");
                    let suffix = if kind == "dir" { "/" } else { "" };
                    listing.push(format!("  {name}{suffix}"));
                }
            }
            let readme = match gh_get(
                http,
                &format!("{GH_API_BASE}/repos/{owner}/{repo}/readme"),
                "application/vnd.github.raw+json",
            )
            .await
            {
                Ok(r) => read_response_text_capped(r, MAX_EXTERNAL_HTML_DOWNLOAD_BYTES)
                    .await
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            let summary = format!(
                "Repository: {owner}/{repo} (default branch: {branch}, license: {spdx})\nDescription: {desc}\n\nTop-level tree:\n{}\n\nREADME:\n{}",
                listing.join("\n"),
                readme
            );
            (
                format!("{owner}/{repo}"),
                spdx,
                summary,
                readme.contains("```"),
            )
        }
        GitHubTarget::FileOrDir {
            owner,
            repo,
            git_ref,
            path,
            line_range,
        } => {
            let (spdx, _) = ensure_repo_meta(http, ledger, owner, repo).await?;
            let encoded_path = path
                .split('/')
                .map(|seg| urlencoding::encode(seg).into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let base_contents =
                format!("{GH_API_BASE}/repos/{owner}/{repo}/contents/{encoded_path}");
            let api_url = match git_ref {
                Some(rf) => {
                    Url::parse_with_params(&base_contents, &[("ref", rf.as_str())])?.to_string()
                }
                None => base_contents,
            };
            let resp = gh_get(http, &api_url, "application/vnd.github.raw+json").await?;
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let text = read_response_text_capped(resp, MAX_EXTERNAL_HTML_DOWNLOAD_BYTES).await?;

            if ct.contains("application/json") && text.trim_start().starts_with('[') {
                if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&text) {
                    let mut lines = vec![format!("Directory listing for {owner}/{repo}/{path}:")];
                    for item in arr.iter().take(100) {
                        let p = item.get("path").and_then(Value::as_str).unwrap_or("");
                        let kind = item.get("type").and_then(Value::as_str).unwrap_or("file");
                        let suffix = if kind == "dir" { "/" } else { "" };
                        lines.push(format!("  {p}{suffix}"));
                    }
                    (
                        format!("{owner}/{repo}/{path}/"),
                        spdx,
                        lines.join("\n"),
                        false,
                    )
                } else {
                    (
                        format!("{owner}/{repo}/{path}"),
                        spdx,
                        slice_lines_numbered(&text, *line_range),
                        true,
                    )
                }
            } else {
                let sliced = slice_lines_numbered(&text, *line_range);
                (format!("{owner}/{repo}/{path}"), spdx, sliced, true)
            }
        }
        GitHubTarget::IssueOrPr {
            owner,
            repo,
            number,
        } => {
            let (spdx, _) = ensure_repo_meta(http, ledger, owner, repo).await?;
            let issue: Value = gh_get(
                http,
                &format!("{GH_API_BASE}/repos/{owner}/{repo}/issues/{number}"),
                "application/vnd.github+json",
            )
            .await?
            .json()
            .await?;
            let title_str = issue
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("(untitled)");
            let state = issue
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let body_str = issue.get("body").and_then(Value::as_str).unwrap_or("");
            let comments: Vec<Value> = gh_get(
                http,
                &format!("{GH_API_BASE}/repos/{owner}/{repo}/issues/{number}/comments?per_page=10"),
                "application/vnd.github+json",
            )
            .await?
            .json()
            .await
            .unwrap_or_default();

            let mut out = format!("#{number} [{state}] {title_str}\n\n{body_str}");
            for c in comments.iter().take(10) {
                let author = c
                    .pointer("/user/login")
                    .and_then(Value::as_str)
                    .unwrap_or("user");
                let cb = c.get("body").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("\n\n--- Comment by @{author} ---\n{cb}"));
            }
            let has_c = out.contains("```");
            (
                format!("{owner}/{repo}#{number}: {title_str}"),
                spdx,
                out,
                has_c,
            )
        }
        GitHubTarget::Commit { owner, repo, sha } => {
            let (spdx, _) = ensure_repo_meta(http, ledger, owner, repo).await?;
            let diff_resp = gh_get(
                http,
                &format!("{GH_API_BASE}/repos/{owner}/{repo}/commits/{sha}"),
                "application/vnd.github.diff",
            )
            .await?;
            let diff =
                read_response_text_capped(diff_resp, MAX_EXTERNAL_HTML_DOWNLOAD_BYTES).await?;
            let short_sha: String = sha.chars().take(10).collect();
            (format!("{owner}/{repo}@{short_sha}"), spdx, diff, true)
        }
    };

    let (truncated, _) = truncate_utf8_bytes(&body, max_bytes);
    let entry = ledger.record(
        canonical_key,
        web_url,
        title,
        Some(spdx),
        has_code,
        default_score,
        None,
    );
    let formatted_block = format!(
        "--- BEGIN SOURCE [{} | {} | license: {}] ---\n{}\n--- END SOURCE [{}] ---",
        entry.id,
        entry.url,
        entry.license_label(),
        truncated,
        entry.id
    );
    let raw_bytes = truncated.len();
    Ok(FetchedSource {
        entry,
        formatted_block,
        raw_bytes,
        short_circuited: false,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageTarget {
    Crate {
        name: String,
        version: Option<String>,
    },
    DocsRs {
        crate_name: String,
        version: Option<String>,
        item_path: Option<String>,
    },
    PyPi {
        package: String,
        version: Option<String>,
    },
    Npm {
        package: String,
        version: Option<String>,
    },
}

fn is_safe_pkg_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && !s.contains("..")
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_safe_version_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '~' | '*'))
}

fn is_safe_docs_subpath(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
}

fn looks_like_semver_segment(seg: &str) -> bool {
    let first = seg.chars().next();
    matches!(first, Some(c) if c.is_ascii_digit() || c == '~') && is_safe_version_ident(seg)
}

impl PackageTarget {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches('@');
        let lower = trimmed.to_ascii_lowercase();

        if let Some(idx) = lower
            .strip_prefix("crate:")
            .map(|_| 6usize)
            .or_else(|| lower.strip_prefix("crates:").map(|_| 7usize))
        {
            return Self::parse_crate_shorthand(&trimmed[idx..]);
        }
        if let Some(idx) = lower
            .strip_prefix("docs:")
            .map(|_| 5usize)
            .or_else(|| lower.strip_prefix("docsrs:").map(|_| 7usize))
        {
            return Self::parse_docs_shorthand(&trimmed[idx..]);
        }
        if lower.starts_with("pypi:") {
            return Self::parse_pypi_shorthand(&trimmed[5..]);
        }
        if lower.starts_with("npm:") {
            return Self::parse_npm_shorthand(&trimmed[4..]);
        }

        let parsed = Url::parse(trimmed).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let host = parsed.host_str()?;
        if host.eq_ignore_ascii_case(CRATES_HOST) || host.eq_ignore_ascii_case(WWW_CRATES_HOST) {
            Self::parse_crates_url(&parsed)
        } else if host.eq_ignore_ascii_case(DOCSRS_HOST) {
            Self::parse_docsrs_url(&parsed)
        } else if host.eq_ignore_ascii_case(PYPI_HOST) || host.eq_ignore_ascii_case(WWW_PYPI_HOST) {
            Self::parse_pypi_url(&parsed)
        } else if host.eq_ignore_ascii_case(NPM_WEB_HOST)
            || host.eq_ignore_ascii_case(WWW_NPM_WEB_HOST)
        {
            Self::parse_npm_web_url(&parsed)
        } else if host.eq_ignore_ascii_case(NPM_REG_HOST) {
            Self::parse_npm_registry_url(&parsed)
        } else {
            None
        }
    }

    fn parse_crate_shorthand(rest: &str) -> Option<Self> {
        let clean = rest.trim().trim_matches('/');
        let (name_raw, ver_opt) = if let Some((n, v)) = clean.split_once('@') {
            (n.trim(), Some(v.trim()))
        } else if let Some((n, v)) = clean.split_once('/') {
            (n.trim(), Some(v.trim()))
        } else {
            (clean, None)
        };
        if !is_safe_pkg_ident(name_raw) {
            return None;
        }
        let version = match ver_opt {
            Some(v) if is_safe_version_ident(v) => Some(v.to_string()),
            Some(_) => return None,
            None => None,
        };
        Some(Self::Crate {
            name: name_raw.to_string(),
            version,
        })
    }

    fn parse_pypi_shorthand(rest: &str) -> Option<Self> {
        let clean = rest.trim().trim_matches('/');
        let (pkg_raw, ver_opt) = if let Some((p, v)) = clean.split_once("==") {
            (p.trim(), Some(v.trim()))
        } else if let Some((p, v)) = clean.split_once('@') {
            (p.trim(), Some(v.trim()))
        } else if let Some((p, v)) = clean.split_once('/') {
            (p.trim(), Some(v.trim()))
        } else {
            (clean, None)
        };
        if !is_safe_pkg_ident(pkg_raw) {
            return None;
        }
        let version = match ver_opt {
            Some(v) if is_safe_version_ident(v) => Some(v.to_string()),
            Some(_) => return None,
            None => None,
        };
        Some(Self::PyPi {
            package: pkg_raw.to_string(),
            version,
        })
    }

    fn parse_docs_shorthand(rest: &str) -> Option<Self> {
        let normalized = rest.trim().replace("::", "/");
        let clean = normalized.trim_matches('/');
        if clean.is_empty() {
            return None;
        }
        let (head, tail_opt) = match clean.split_once('/') {
            Some((h, t)) => (h.trim(), Some(t.trim_matches('/'))),
            None => (clean, None),
        };
        let (crate_raw, explicit_ver) = match head.split_once('@') {
            Some((c, v)) => {
                if !is_safe_version_ident(v) {
                    return None;
                }
                (c.trim(), Some(v.to_string()))
            }
            None => (head, None),
        };
        if !is_safe_pkg_ident(crate_raw) {
            return None;
        }
        Self::normalize_docs_target(crate_raw, explicit_ver, tail_opt, false)
    }

    fn parse_crates_url(parsed: &Url) -> Option<Self> {
        let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segs.len() < 2 || segs[0] != "crates" {
            return None;
        }
        let name = segs[1];
        if !is_safe_pkg_ident(name) {
            return None;
        }
        let version = if segs.len() >= 3
            && !matches!(
                segs[2],
                "versions" | "dependencies" | "reverse_dependencies"
            ) {
            if !is_safe_version_ident(segs[2]) {
                return None;
            }
            Some(segs[2].to_string())
        } else {
            None
        };
        Some(Self::Crate {
            name: name.to_string(),
            version,
        })
    }

    fn parse_docsrs_url(parsed: &Url) -> Option<Self> {
        let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segs.is_empty() || matches!(segs[0], "about" | "releases" | "-" | "rustdoc") {
            return None;
        }
        if segs[0] == "crate" {
            if segs.len() < 2 || !is_safe_pkg_ident(segs[1]) {
                return None;
            }
            let ver = segs.get(2).copied().and_then(|v| {
                if matches!(v, "latest" | "newest" | "*") {
                    None
                } else if is_safe_version_ident(v) {
                    Some(v.to_string())
                } else {
                    None
                }
            });
            return Some(Self::DocsRs {
                crate_name: segs[1].to_string(),
                version: ver,
                item_path: None,
            });
        }

        let crate_raw = segs[0];
        if !is_safe_pkg_ident(crate_raw) {
            return None;
        }
        let tail = if segs.len() > 1 {
            Some(segs[1..].join("/"))
        } else {
            None
        };
        Self::normalize_docs_target(crate_raw, None, tail.as_deref(), true)
    }

    fn parse_pypi_url(parsed: &Url) -> Option<Self> {
        let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segs.len() < 2 || segs[0] != "project" {
            return None;
        }
        let pkg = segs[1];
        if !is_safe_pkg_ident(pkg) {
            return None;
        }
        let version = if segs.len() >= 3 {
            if !is_safe_version_ident(segs[2]) {
                return None;
            }
            Some(segs[2].to_string())
        } else {
            None
        };
        Some(Self::PyPi {
            package: pkg.to_string(),
            version,
        })
    }

    fn normalize_npm_pkg_and_ver(pkg_raw: &str, ver_opt: Option<&str>) -> Option<Self> {
        let pkg = pkg_raw.trim();
        if let Some(scoped) = pkg.strip_prefix('@') {
            let (scope, name) = scoped.split_once('/')?;
            if name.contains('/') || !is_safe_pkg_ident(scope) || !is_safe_pkg_ident(name) {
                return None;
            }
        } else if !is_safe_pkg_ident(pkg) {
            return None;
        }

        let version = match ver_opt.map(str::trim).filter(|v| !v.is_empty()) {
            None => None,
            Some(v) if v.eq_ignore_ascii_case("latest") => None,
            Some(v) if is_safe_version_ident(v) => Some(v.to_string()),
            Some(_) => return None,
        };

        Some(Self::Npm {
            package: pkg.to_string(),
            version,
        })
    }

    fn parse_npm_shorthand(rest: &str) -> Option<Self> {
        let decoded = if rest.contains('%') {
            percent_decode(rest)
        } else {
            rest.to_string()
        };
        let clean = decoded.trim().trim_matches('/');
        if clean.is_empty() {
            return None;
        }
        if let Some(after_at) = clean.strip_prefix('@') {
            let mut segs = after_at.splitn(3, '/');
            let scope = segs.next()?.trim();
            let name_and_ver = segs.next()?.trim();
            let slash_ver = segs.next().map(str::trim).filter(|s| !s.is_empty());

            let (name, inline_ver) = if let Some((n, v)) = name_and_ver.split_once("==") {
                (n.trim(), Some(v.trim()))
            } else if let Some((n, v)) = name_and_ver.split_once('@') {
                (n.trim(), Some(v.trim()))
            } else {
                (name_and_ver, None)
            };
            if inline_ver.is_some() && slash_ver.is_some() {
                return None;
            }
            let full_pkg = format!("@{scope}/{name}");
            return Self::normalize_npm_pkg_and_ver(&full_pkg, inline_ver.or(slash_ver));
        }

        let (pkg_raw, ver_opt) = if let Some((p, v)) = clean.split_once("==") {
            (p.trim(), Some(v.trim()))
        } else if let Some((p, v)) = clean.split_once('@') {
            (p.trim(), Some(v.trim()))
        } else if let Some((p, v)) = clean.split_once('/') {
            (p.trim(), Some(v.trim()))
        } else {
            (clean, None)
        };
        Self::normalize_npm_pkg_and_ver(pkg_raw, ver_opt)
    }

    fn parse_npm_web_url(parsed: &Url) -> Option<Self> {
        let segs: Vec<String> = parsed
            .path_segments()?
            .filter(|s| !s.is_empty())
            .map(percent_decode)
            .collect();
        if segs.len() < 2 || segs[0] != "package" {
            return None;
        }
        if segs[1].starts_with('@') {
            if segs[1].contains('/') {
                let ver = if segs.len() >= 4 && segs[2] == "v" {
                    Some(segs[3].as_str())
                } else {
                    None
                };
                return Self::normalize_npm_pkg_and_ver(&segs[1], ver);
            }
            if segs.len() < 3 {
                return None;
            }
            let full_pkg = format!("{}/{}", segs[1], segs[2]);
            let ver = if segs.len() >= 5 && segs[3] == "v" {
                Some(segs[4].as_str())
            } else {
                None
            };
            Self::normalize_npm_pkg_and_ver(&full_pkg, ver)
        } else {
            let ver = if segs.len() >= 4 && segs[2] == "v" {
                Some(segs[3].as_str())
            } else {
                None
            };
            Self::normalize_npm_pkg_and_ver(&segs[1], ver)
        }
    }

    fn parse_npm_registry_url(parsed: &Url) -> Option<Self> {
        let raw_segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if raw_segs.is_empty() || raw_segs.contains(&"-") {
            return None;
        }
        let segs: Vec<String> = raw_segs.into_iter().map(percent_decode).collect();
        if segs[0].starts_with('@') {
            if segs[0].contains('/') {
                if segs.len() > 2 {
                    return None;
                }
                return Self::normalize_npm_pkg_and_ver(&segs[0], segs.get(1).map(String::as_str));
            }
            if segs.len() < 2 || segs.len() > 3 {
                return None;
            }
            let full_pkg = format!("{}/{}", segs[0], segs[1]);
            Self::normalize_npm_pkg_and_ver(&full_pkg, segs.get(2).map(String::as_str))
        } else {
            if segs.len() > 2 {
                return None;
            }
            Self::normalize_npm_pkg_and_ver(&segs[0], segs.get(1).map(String::as_str))
        }
    }

    fn normalize_docs_target(
        crate_raw: &str,
        mut version: Option<String>,
        tail_opt: Option<&str>,
        from_web_url: bool,
    ) -> Option<Self> {
        let mut rem = tail_opt.unwrap_or("").trim_matches('/');
        let mut peeled_version_seg = false;

        if version.is_none() && !rem.is_empty() {
            let (first, after) = match rem.split_once('/') {
                Some((f, a)) => (f, a),
                None => (rem, ""),
            };
            if matches!(first, "latest" | "newest" | "*") {
                peeled_version_seg = true;
                rem = after;
            } else if looks_like_semver_segment(first) {
                version = Some(first.to_string());
                peeled_version_seg = true;
                rem = after;
            }
        }

        if (from_web_url || peeled_version_seg) && !rem.is_empty() && !rem.starts_with("src/") {
            let mod_root = crate_raw.replace('-', "_");
            if rem == mod_root || rem == crate_raw || rem == "index.html" {
                rem = "";
            } else if let Some(stripped) = rem.strip_prefix(&format!("{mod_root}/")) {
                rem = stripped;
            } else if let Some(stripped) = rem.strip_prefix(&format!("{crate_raw}/")) {
                rem = stripped;
            }
        }

        if rem == "index.html" {
            rem = "";
        }

        let item_path = if rem.is_empty() {
            None
        } else {
            if !is_safe_docs_subpath(rem) {
                return None;
            }
            Some(rem.to_string())
        };

        Some(Self::DocsRs {
            crate_name: crate_raw.to_string(),
            version,
            item_path,
        })
    }

    pub fn canonical_key_and_url(&self) -> (String, String) {
        match self {
            Self::Crate { name, version } => {
                let norm = name.to_ascii_lowercase();
                match version {
                    Some(v) => (
                        format!("crate:{norm}@{v}"),
                        format!("{CRATES_WEB_BASE}/{name}/{v}"),
                    ),
                    None => (format!("crate:{norm}"), format!("{CRATES_WEB_BASE}/{name}")),
                }
            }
            Self::DocsRs {
                crate_name,
                version,
                item_path,
            } => {
                let norm = crate_name.to_ascii_lowercase();
                let ver_seg = version.as_deref().unwrap_or("latest");
                let ver_key = version
                    .as_deref()
                    .map(|v| format!("@{v}"))
                    .unwrap_or_default();
                let mod_root = crate_name.replace('-', "_");
                match item_path {
                    Some(p) => {
                        let web = if p.starts_with("src/") {
                            format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver_seg}/{p}")
                        } else {
                            format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver_seg}/{mod_root}/{p}")
                        };
                        (format!("docs:{norm}{ver_key}/{p}"), web)
                    }
                    None => (
                        format!("docs:{norm}{ver_key}"),
                        format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver_seg}/{mod_root}/"),
                    ),
                }
            }
            Self::PyPi { package, version } => {
                let norm = package.to_ascii_lowercase().replace('_', "-");
                match version {
                    Some(v) => (
                        format!("pypi:{norm}@{v}"),
                        format!("{PYPI_WEB_BASE}/{package}/{v}/"),
                    ),
                    None => (
                        format!("pypi:{norm}"),
                        format!("{PYPI_WEB_BASE}/{package}/"),
                    ),
                }
            }
            Self::Npm { package, version } => {
                let norm = package.to_ascii_lowercase();
                match version {
                    Some(v) => (
                        format!("npm:{norm}@{v}"),
                        format!("{NPM_WEB_BASE}/{package}/v/{v}"),
                    ),
                    None => (format!("npm:{norm}"), format!("{NPM_WEB_BASE}/{package}")),
                }
            }
        }
    }
}

pub fn build_docsrs_candidate_urls(
    crate_name: &str,
    version: Option<&str>,
    item_path: Option<&str>,
) -> Vec<String> {
    let ver = version.unwrap_or("latest");
    let mod_root = crate_name.replace('-', "_");

    let Some(raw_path) = item_path
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty())
    else {
        return vec![
            format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver}/{mod_root}/index.html"),
            format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver}/"),
        ];
    };

    if raw_path.starts_with("src/") {
        return vec![format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver}/{raw_path}")];
    }

    if raw_path.ends_with(".html") {
        return vec![
            format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver}/{mod_root}/{raw_path}"),
            format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver}/{raw_path}"),
        ];
    }

    let (parent_dir, last_seg) = match raw_path.rsplit_once('/') {
        Some((p, l)) => (p, l),
        None => ("", raw_path),
    };
    let prefix = if parent_dir.is_empty() {
        format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver}/{mod_root}")
    } else {
        format!("{DOCSRS_WEB_BASE}/{crate_name}/{ver}/{mod_root}/{parent_dir}")
    };

    if last_seg
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
    {
        vec![
            format!("{prefix}/struct.{last_seg}.html"),
            format!("{prefix}/trait.{last_seg}.html"),
            format!("{prefix}/enum.{last_seg}.html"),
            format!("{prefix}/type.{last_seg}.html"),
        ]
    } else {
        vec![
            format!("{prefix}/{last_seg}/index.html"),
            format!("{prefix}/fn.{last_seg}.html"),
            format!("{prefix}/macro.{last_seg}.html"),
            format!("{prefix}/attr.{last_seg}.html"),
        ]
    }
}

pub fn extract_rustdoc_main_section(html: &str) -> &str {
    if let Some(id_pos) = html
        .find("id=\"main-content\"")
        .or_else(|| html.find("id='main-content'"))
    {
        let start = html[..id_pos].rfind('<').unwrap_or(id_pos);
        return &html[start..];
    }
    html
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let gt = lower[open..].find('>')? + open + 1;
    let close = lower[gt..].find("</title>")? + gt;
    let decoded = decode_html_entities(html[gt..close].trim());
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

pub fn extract_npm_license(manifest: &Value) -> String {
    if let Some(lic_val) = manifest.get("license") {
        if let Some(s) = lic_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
        if let Some(t) = lic_val
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return t.to_string();
        }
    }
    if let Some(arr) = manifest.get("licenses").and_then(Value::as_array) {
        let mut items = Vec::new();
        for item in arr {
            let tok_opt = item
                .as_str()
                .or_else(|| item.get("type").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(tok) = tok_opt {
                if !items.iter().any(|existing| existing == tok) {
                    items.push(tok.to_string());
                }
            }
        }
        if !items.is_empty() {
            return items.join(" OR ");
        }
    }
    "UNSPECIFIED".to_string()
}

pub fn extract_pypi_license(info: &Value) -> String {
    if let Some(expr) = info
        .get("license_expression")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
    {
        return expr.to_string();
    }

    if let Some(lic) = info
        .get("license")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
    {
        if !lic.contains('\n') && lic.len() <= 48 {
            return lic.to_string();
        }
    }

    if let Some(classifiers) = info.get("classifiers").and_then(Value::as_array) {
        let mut mapped = Vec::new();
        for c in classifiers.iter().filter_map(Value::as_str) {
            if let Some(rest) = c.strip_prefix("License ::") {
                let leaf = rest.rsplit("::").next().unwrap_or(rest).trim();
                if leaf.is_empty() || leaf.eq_ignore_ascii_case("OSI Approved") {
                    continue;
                }
                let spdx = match leaf {
                    "MIT License" => "MIT",
                    "Apache Software License" => "Apache-2.0",
                    "BSD License" => "BSD",
                    "ISC License (ISCL)" => "ISC",
                    "Mozilla Public License 2.0 (MPL 2.0)" => "MPL-2.0",
                    "GNU General Public License v3 (GPLv3)" => "GPL-3.0",
                    "GNU General Public License v3 or later (GPLv3+)" => "GPL-3.0-or-later",
                    "GNU General Public License v2 (GPLv2)" => "GPL-2.0",
                    "GNU Lesser General Public License v3 (LGPLv3)" => "LGPL-3.0",
                    "GNU Affero General Public License v3" => "AGPL-3.0",
                    "Python Software Foundation License" => "PSF-2.0",
                    "Unlicense" | "The Unlicense (Unlicense)" => "Unlicense",
                    other => other,
                };
                if !mapped.contains(&spdx.to_string()) {
                    mapped.push(spdx.to_string());
                }
            }
        }
        if !mapped.is_empty() {
            return mapped.join(" OR ");
        }
    }

    if let Some(blob) = info.get("license").and_then(Value::as_str) {
        let head: String = blob
            .chars()
            .take(240)
            .collect::<String>()
            .to_ascii_uppercase();
        if head.contains("MIT LICENSE")
            || head.contains("PERMISSION IS HEREBY GRANTED, FREE OF CHARGE")
        {
            return "MIT".to_string();
        }
        if head.contains("APACHE LICENSE") && head.contains("2.0") {
            return "Apache-2.0".to_string();
        }
        if head.contains("GNU GENERAL PUBLIC LICENSE") {
            return "GPL".to_string();
        }
        if head.contains("BSD") {
            return "BSD".to_string();
        }
    }

    "UNSPECIFIED".to_string()
}

async fn lookup_crates_io_spdx(
    http: &Client,
    ledger: &mut SourceLedger,
    crate_name: &str,
    version: Option<&str>,
) -> Option<String> {
    let cache_bucket = match version {
        Some(v) => format!("{crate_name}@{v}"),
        None => crate_name.to_string(),
    };
    if let Some(cached) = ledger.cached_repo_license("crates_io", &cache_bucket) {
        return Some(cached);
    }

    let client = external_http_client(http);
    let url = match version {
        Some(v) => format!("{CRATES_API_BASE}/{crate_name}/{v}"),
        None => format!("{CRATES_API_BASE}/{crate_name}"),
    };
    let resp = client
        .get(&url)
        .header("User-Agent", COLAB_USER_AGENT)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    let spdx = val
        .pointer("/version/license")
        .and_then(Value::as_str)
        .or_else(|| val.pointer("/versions/0/license").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    ledger.cache_repo_license("crates_io", &cache_bucket, &spdx);
    if version.is_none() {
        ledger.cache_repo_license("crates_io", crate_name, &spdx);
    }
    Some(spdx)
}

pub async fn fetch_package_target(
    http: &Client,
    target: &PackageTarget,
    ledger: &mut SourceLedger,
    max_bytes: usize,
    default_score: u8,
    autonomous: bool,
) -> Result<FetchedSource> {
    let (canonical_key, mut web_url) = target.canonical_key_and_url();
    if autonomous {
        if let Some(prev) = ledger.get_by_key(&canonical_key) {
            if prev.score == SCORE_DEAD_END {
                let msg = format!(
                    "--- BEGIN SOURCE [{} | skipped dead-end] ---\nAlready inspected '{}' earlier (marked score 0/3{}). Skipping duplicate fetch.\n--- END SOURCE [{}] ---",
                    prev.id,
                    prev.url,
                    prev.note
                        .as_deref()
                        .map(|n| format!(": {n}"))
                        .unwrap_or_default(),
                    prev.id
                );
                return Ok(FetchedSource {
                    entry: prev.clone(),
                    raw_bytes: msg.len(),
                    formatted_block: msg,
                    short_circuited: true,
                });
            }
        }
    }

    let client = external_http_client(http);

    let (title, spdx_opt, body, has_code) = match target {
        PackageTarget::Crate { name, version } => {
            let crate_url = format!("{CRATES_API_BASE}/{name}");
            let resp = client
                .get(&crate_url)
                .header("User-Agent", COLAB_USER_AGENT)
                .header("Accept", "application/json")
                .send()
                .await
                .with_context(|| format!("{CRATES_HOST} request failed for '{name}'"))?;
            if !resp.status().is_success() {
                bail!("{CRATES_HOST} HTTP {} for crate '{}'", resp.status(), name);
            }
            let root: Value = resp.json().await?;
            let krate = root.get("crate").unwrap_or(&Value::Null);
            let desc = krate
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("(no description)")
                .trim();
            let default_ver = krate
                .get("max_stable_version")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| krate.get("newest_version").and_then(Value::as_str))
                .or_else(|| krate.get("max_version").and_then(Value::as_str))
                .unwrap_or("latest");
            let resolved_ver = version.as_deref().unwrap_or(default_ver);

            let mut ver_obj_owned: Option<Value> = root
                .get("versions")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|v| v.get("num").and_then(Value::as_str) == Some(resolved_ver))
                        .or_else(|| if version.is_none() { arr.first() } else { None })
                        .cloned()
                });

            if ver_obj_owned.is_none() {
                let ver_url = format!("{CRATES_API_BASE}/{name}/{resolved_ver}");
                let v_resp = client
                    .get(&ver_url)
                    .header("User-Agent", COLAB_USER_AGENT)
                    .header("Accept", "application/json")
                    .send()
                    .await?;
                if !v_resp.status().is_success() {
                    bail!(
                        "{CRATES_HOST} HTTP {} for crate '{}@{}'",
                        v_resp.status(),
                        name,
                        resolved_ver
                    );
                }
                let v_json: Value = v_resp.json().await?;
                ver_obj_owned = v_json.get("version").cloned();
            }

            let ver_val = ver_obj_owned.unwrap_or(Value::Null);
            let spdx = ver_val
                .get("license")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("UNSPECIFIED")
                .to_string();
            ledger.cache_repo_license("crates_io", name, &spdx);
            ledger.cache_repo_license("crates_io", &format!("{name}@{resolved_ver}"), &spdx);

            let msrv = ver_val
                .get("rust_version")
                .and_then(Value::as_str)
                .map(|r| format!(", MSRV: {r}"))
                .unwrap_or_default();
            let repo = krate
                .get("repository")
                .and_then(Value::as_str)
                .unwrap_or("n/a");
            let docs = krate
                .get("documentation")
                .and_then(Value::as_str)
                .unwrap_or("n/a");

            let mut feature_lines = Vec::new();
            if let Some(feats) = ver_val.get("features").and_then(Value::as_object) {
                for (fname, enabled) in feats.iter().take(25) {
                    let items: Vec<&str> = enabled
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).take(8).collect())
                        .unwrap_or_default();
                    feature_lines.push(format!("  {fname} = [{}]", items.join(", ")));
                }
            }

            let mut dep_lines = Vec::new();
            let deps_url = format!("{CRATES_API_BASE}/{name}/{resolved_ver}/dependencies");
            if let Ok(d_resp) = client
                .get(&deps_url)
                .header("User-Agent", COLAB_USER_AGENT)
                .header("Accept", "application/json")
                .send()
                .await
            {
                if d_resp.status().is_success() {
                    if let Ok(d_json) = d_resp.json::<Value>().await {
                        if let Some(arr) = d_json.get("dependencies").and_then(Value::as_array) {
                            for dep in arr
                                .iter()
                                .filter(|d| d.get("kind").and_then(Value::as_str) != Some("dev"))
                                .take(35)
                            {
                                let cid = dep.get("crate_id").and_then(Value::as_str).unwrap_or("");
                                let req = dep.get("req").and_then(Value::as_str).unwrap_or("*");
                                let opt = if dep
                                    .get("optional")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false)
                                {
                                    " (optional)"
                                } else {
                                    ""
                                };
                                dep_lines.push(format!("  {cid} {req}{opt}"));
                            }
                        }
                    }
                }
            }

            let mut readme_clean = String::new();
            let readme_url = format!("{CRATES_API_BASE}/{name}/{resolved_ver}/readme");
            if let Ok(r_resp) = client
                .get(&readme_url)
                .header("User-Agent", COLAB_USER_AGENT)
                .send()
                .await
            {
                if r_resp.status().is_success() {
                    if let Ok(raw_rm) = r_resp.text().await {
                        readme_clean = if raw_rm.contains('<') {
                            strip_html_preserving_code(&raw_rm)
                        } else {
                            raw_rm
                        };
                    }
                }
            }

            let summary = format!(
                "Crate: {name} v{resolved_ver} (license: {spdx}{msrv})\nDescription: {desc}\nRepository: {repo} | Docs: {docs}\n\nFeatures:\n{}\n\nDependencies:\n{}\n\nREADME:\n{}",
                if feature_lines.is_empty() {
                    "  (none)".to_string()
                } else {
                    feature_lines.join("\n")
                },
                if dep_lines.is_empty() {
                    "  (none)".to_string()
                } else {
                    dep_lines.join("\n")
                },
                readme_clean
            );
            let has_c = readme_clean.contains("```");
            (
                format!("crate:{name}@{resolved_ver}"),
                Some(spdx),
                summary,
                has_c,
            )
        }
        PackageTarget::DocsRs {
            crate_name,
            version,
            item_path,
        } => {
            let candidates =
                build_docsrs_candidate_urls(crate_name, version.as_deref(), item_path.as_deref());
            let mut html_opt: Option<String> = None;
            let mut last_status = None;

            for cand in &candidates {
                let resp = client
                    .get(cand)
                    .header("User-Agent", COLAB_USER_AGENT)
                    .send()
                    .await
                    .with_context(|| format!("{DOCSRS_HOST} request failed for {cand}"))?;
                if resp.status().is_success() {
                    web_url = resp.url().as_str().to_string();
                    html_opt = Some(resp.text().await?);
                    break;
                }
                last_status = Some(resp.status());
            }

            let Some(raw_html) = html_opt else {
                let st = last_status
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "404 Not Found".to_string());
                bail!(
                    "{DOCSRS_HOST} returned {} for '{}' (tried: {})",
                    st,
                    canonical_key,
                    candidates.join(", ")
                );
            };

            let page_title = extract_html_title(&raw_html).unwrap_or_else(|| canonical_key.clone());
            let main_slice = extract_rustdoc_main_section(&raw_html);
            let cleaned = strip_html_preserving_code(main_slice);
            let spdx = lookup_crates_io_spdx(http, ledger, crate_name, version.as_deref()).await;
            let has_c = cleaned.contains("```") || cleaned.contains("pub ");
            (format!("{DOCSRS_HOST}: {page_title}"), spdx, cleaned, has_c)
        }
        PackageTarget::PyPi { package, version } => {
            let api_url = match version {
                Some(v) => format!("{PYPI_API_BASE}/{package}/{v}/json"),
                None => format!("{PYPI_API_BASE}/{package}/json"),
            };
            let resp = client
                .get(&api_url)
                .header("User-Agent", COLAB_USER_AGENT)
                .header("Accept", "application/json")
                .send()
                .await
                .with_context(|| format!("PyPI request failed for '{package}'"))?;
            if !resp.status().is_success() {
                bail!("PyPI HTTP {} for package '{}'", resp.status(), package);
            }
            let val: Value = resp.json().await?;
            let info = val.get("info").unwrap_or(&Value::Null);
            let resolved_name = info.get("name").and_then(Value::as_str).unwrap_or(package);
            let resolved_ver = info
                .get("version")
                .and_then(Value::as_str)
                .or(version.as_deref())
                .unwrap_or("latest");
            let summary_line = info
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("(no summary)")
                .trim();
            let req_py = info
                .get("requires_python")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unspecified");
            let spdx = extract_pypi_license(info);

            let mut urls_lines = Vec::new();
            if let Some(p_urls) = info.get("project_urls").and_then(Value::as_object) {
                for (k, v) in p_urls.iter().take(6) {
                    if let Some(u) = v.as_str() {
                        urls_lines.push(format!("  {k}: {u}"));
                    }
                }
            }

            let mut req_lines = Vec::new();
            if let Some(reqs) = info.get("requires_dist").and_then(Value::as_array) {
                for r in reqs.iter().filter_map(Value::as_str).take(35) {
                    req_lines.push(format!("  {r}"));
                }
            }

            let raw_desc = info
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let desc_ct = info
                .get("description_content_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let cleaned_desc = if desc_ct.contains("html")
                || raw_desc.trim_start().starts_with("<!DOCTYPE")
                || raw_desc.contains("<html")
            {
                strip_html_preserving_code(raw_desc)
            } else {
                raw_desc.to_string()
            };

            let report = format!(
                "PyPI Package: {resolved_name} v{resolved_ver} (license: {spdx}, requires_python: {req_py})\nSummary: {summary_line}\n\nProject URLs:\n{}\n\nDependencies (requires_dist):\n{}\n\nDescription:\n{}",
                if urls_lines.is_empty() {
                    "  (none)".to_string()
                } else {
                    urls_lines.join("\n")
                },
                if req_lines.is_empty() {
                    "  (none)".to_string()
                } else {
                    req_lines.join("\n")
                },
                cleaned_desc
            );
            let has_c = cleaned_desc.contains("```") || cleaned_desc.contains(">>> ");
            (
                format!("pypi:{resolved_name}@{resolved_ver}"),
                Some(spdx),
                report,
                has_c,
            )
        }
        PackageTarget::Npm { package, version } => {
            let ver_query = version.as_deref().unwrap_or("latest");
            let encoded_pkg = package.replace('/', "%2F");
            let mut ver_urls = vec![format!("{NPM_API_BASE}/{package}/{ver_query}")];
            if encoded_pkg != *package {
                ver_urls.push(format!("{NPM_API_BASE}/{encoded_pkg}/{ver_query}"));
            }

            let mut ver_manifest: Option<Value> = None;
            let mut packument_readme: Option<String> = None;
            let mut last_status = None;

            for v_url in &ver_urls {
                let resp = client
                    .get(v_url)
                    .header("User-Agent", COLAB_USER_AGENT)
                    .header("Accept", "application/json")
                    .send()
                    .await
                    .with_context(|| format!("{NPM_REG_HOST} request failed for '{package}'"))?;
                if resp.status().is_success() {
                    ver_manifest = Some(resp.json().await?);
                    break;
                }
                last_status = Some(resp.status());
            }

            if ver_manifest.is_none() {
                let pack_url = format!("{NPM_API_BASE}/{encoded_pkg}");
                let p_resp = client
                    .get(&pack_url)
                    .header("User-Agent", COLAB_USER_AGENT)
                    .header("Accept", "application/json")
                    .send()
                    .await
                    .with_context(|| {
                        format!("{NPM_REG_HOST} packument request failed for '{package}'")
                    })?;
                if !p_resp.status().is_success() {
                    let st = last_status.unwrap_or_else(|| p_resp.status());
                    bail!("{NPM_REG_HOST} HTTP {st} for npm package '{package}'");
                }
                let root: Value = p_resp.json().await?;
                packument_readme = root
                    .get("readme")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "ERROR: No README data found!")
                    .map(str::to_string);
                let resolved_tag = root
                    .get("dist-tags")
                    .and_then(|dt| dt.get(ver_query))
                    .and_then(Value::as_str)
                    .unwrap_or(ver_query);
                ver_manifest = root
                    .get("versions")
                    .and_then(|vs| vs.get(resolved_tag))
                    .cloned();
                if ver_manifest.is_none() {
                    bail!(
                        "{NPM_REG_HOST} version '{ver_query}' not found for npm package '{package}'"
                    );
                }
            }

            let manifest = ver_manifest.unwrap_or(Value::Null);
            let resolved_name = manifest
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(package);
            let resolved_ver = manifest
                .get("version")
                .and_then(Value::as_str)
                .or(version.as_deref())
                .unwrap_or("latest");
            let desc = manifest
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("(no description)")
                .trim();
            let spdx = extract_npm_license(&manifest);
            ledger.cache_repo_license("npmjs", resolved_name, &spdx);
            ledger.cache_repo_license("npmjs", &format!("{resolved_name}@{resolved_ver}"), &spdx);

            let node_engine = manifest
                .pointer("/engines/node")
                .and_then(Value::as_str)
                .map(|n| format!(", node: {n}"))
                .unwrap_or_default();
            let ts_types = manifest
                .get("types")
                .or_else(|| manifest.get("typings"))
                .and_then(Value::as_str)
                .or_else(|| manifest.pointer("/exports/./types").and_then(Value::as_str))
                .map(|t| format!(", types: {t}"))
                .unwrap_or_default();

            let homepage = manifest
                .get("homepage")
                .and_then(Value::as_str)
                .unwrap_or("n/a");
            let repo_raw = manifest
                .get("repository")
                .and_then(|r| r.as_str().or_else(|| r.get("url").and_then(Value::as_str)))
                .unwrap_or("n/a");
            let repo = repo_raw.strip_prefix("git+").unwrap_or(repo_raw);

            let mut dep_lines = Vec::new();
            if let Some(deps) = manifest.get("dependencies").and_then(Value::as_object) {
                for (k, v) in deps.iter().take(30) {
                    let req = v.as_str().unwrap_or("*");
                    dep_lines.push(format!("  {k}: {req}"));
                }
            }
            if let Some(peers) = manifest.get("peerDependencies").and_then(Value::as_object) {
                for (k, v) in peers.iter().take(15) {
                    let req = v.as_str().unwrap_or("*");
                    dep_lines.push(format!("  {k}: {req} (peer)"));
                }
            }
            if let Some(opts) = manifest
                .get("optionalDependencies")
                .and_then(Value::as_object)
            {
                for (k, v) in opts.iter().take(10) {
                    let req = v.as_str().unwrap_or("*");
                    dep_lines.push(format!("  {k}: {req} (optional)"));
                }
            }

            let mut readme_raw = manifest
                .get("readme")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "ERROR: No README data found!")
                .map(str::to_string)
                .or(packument_readme)
                .unwrap_or_default();

            if readme_raw.is_empty() {
                let mut candidates = Vec::new();
                if let Some(rf) = manifest
                    .get("readmeFilename")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.contains(".."))
                {
                    candidates.push(rf.to_string());
                }
                if !candidates.iter().any(|c| c == "README.md") {
                    candidates.push("README.md".to_string());
                }
                for fname in candidates {
                    let cdn_url =
                        format!("{JSDELIVR_NPM_BASE}/{resolved_name}@{resolved_ver}/{fname}");
                    if let Ok(c_resp) = client
                        .get(&cdn_url)
                        .header("User-Agent", COLAB_USER_AGENT)
                        .timeout(Duration::from_secs(8))
                        .send()
                        .await
                    {
                        if c_resp.status().is_success() {
                            if let Ok(txt) =
                                read_response_text_capped(c_resp, MAX_EXTERNAL_HTML_DOWNLOAD_BYTES)
                                    .await
                            {
                                if !txt.trim().is_empty() {
                                    readme_raw = txt;
                                    break;
                                }
                            }
                        }
                    }
                }
            }

            if readme_raw.is_empty() {
                let pack_url = format!("{NPM_API_BASE}/{encoded_pkg}");
                if let Ok(p_resp) = client
                    .get(&pack_url)
                    .header("User-Agent", COLAB_USER_AGENT)
                    .header("Accept", "application/json")
                    .timeout(Duration::from_secs(8))
                    .send()
                    .await
                {
                    if p_resp.status().is_success()
                        && p_resp.content_length().unwrap_or(0) <= 2_500_000
                    {
                        if let Ok(raw_pack) = read_response_text_capped(p_resp, 2_500_000).await {
                            if let Ok(p_json) = serde_json::from_str::<Value>(&raw_pack) {
                                if let Some(rm) = p_json
                                    .get("readme")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| {
                                        !s.is_empty() && *s != "ERROR: No README data found!"
                                    })
                                {
                                    readme_raw = rm.to_string();
                                }
                            }
                        }
                    }
                }
            }

            let readme_clean = if readme_raw.trim_start().starts_with("<!DOCTYPE")
                || readme_raw.contains("<html")
            {
                strip_html_preserving_code(&readme_raw)
            } else {
                readme_raw
            };

            let summary = format!(
                "npm Package: {resolved_name} v{resolved_ver} (license: {spdx}{node_engine}{ts_types})\nDescription: {desc}\nRepository: {repo} | Homepage: {homepage}\n\nDependencies:\n{}\n\nREADME:\n{}",
                if dep_lines.is_empty() {
                    "  (none)".to_string()
                } else {
                    dep_lines.join("\n")
                },
                readme_clean
            );
            let has_c = readme_clean.contains("```") || !ts_types.is_empty();
            (
                format!("npm:{resolved_name}@{resolved_ver}"),
                Some(spdx),
                summary,
                has_c,
            )
        }
    };

    let (truncated, _) = truncate_utf8_bytes(&body, max_bytes);
    let entry = ledger.record(
        canonical_key,
        web_url,
        title,
        spdx_opt,
        has_code,
        default_score,
        None,
    );
    let formatted_block = format!(
        "--- BEGIN SOURCE [{} | {} | license: {}] ---\n{}\n--- END SOURCE [{}] ---",
        entry.id,
        entry.url,
        entry.license_label(),
        truncated,
        entry.id
    );
    let raw_bytes = truncated.len();
    Ok(FetchedSource {
        entry,
        formatted_block,
        raw_bytes,
        short_circuited: false,
    })
}
pub async fn fetch_url_target(
    http: &Client,
    raw_url: &str,
    ledger: &mut SourceLedger,
    max_bytes: usize,
    default_score: u8,
    autonomous: bool,
) -> Result<FetchedSource> {
    if let Some(gh) = GitHubTarget::parse(raw_url) {
        return fetch_github_target(http, &gh, ledger, max_bytes, default_score, autonomous).await;
    }
    if let Some(pkg) = PackageTarget::parse(raw_url) {
        return fetch_package_target(http, &pkg, ledger, max_bytes, default_score, autonomous)
            .await;
    }

    let parsed = Url::parse(raw_url.trim()).with_context(|| format!("Invalid URL '{raw_url}'"))?;
    if autonomous {
        validate_autonomous_url(&parsed)?;
    } else if !matches!(parsed.scheme(), "http" | "https") {
        bail!("Only http and https URLs are supported.");
    }

    let canonical = parsed.as_str().to_string();
    if autonomous {
        if let Some(prev) = ledger.get_by_key(&canonical) {
            if prev.score == SCORE_DEAD_END {
                let msg = format!(
                    "--- BEGIN SOURCE [{} | skipped dead-end] ---\nAlready inspected '{}' earlier (marked score 0/3). Skipping duplicate fetch.\n--- END SOURCE [{}] ---",
                    prev.id, prev.url, prev.id
                );
                return Ok(FetchedSource {
                    entry: prev.clone(),
                    raw_bytes: msg.len(),
                    formatted_block: msg,
                    short_circuited: true,
                });
            }
        }
    }

    let resp = if autonomous {
        fetch_autonomous_response_pinned(&parsed).await?
    } else {
        let client = external_http_client(http);
        client
            .get(parsed.clone())
            .header("User-Agent", COLAB_USER_AGENT)
            .send()
            .await
            .with_context(|| format!("HTTP GET failed for {canonical}"))?
    };

    if !resp.status().is_success() {
        bail!("HTTP {} fetching {}", resp.status(), canonical);
    }

    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw_text = read_response_text_capped(resp, MAX_EXTERNAL_HTML_DOWNLOAD_BYTES).await?;

    let cleaned = if ct.contains("text/html")
        || raw_text.trim_start().starts_with("<!DOCTYPE")
        || raw_text.contains("<html")
    {
        strip_html_preserving_code(&raw_text)
    } else {
        raw_text
    };

    let has_code = cleaned.contains("```")
        || ct.contains("rust")
        || ct.contains("python")
        || ct.contains("javascript");
    let (truncated, _) = truncate_utf8_bytes(&cleaned, max_bytes);
    let title = parsed
        .host_str()
        .map(|h| format!("{h}{}", parsed.path()))
        .unwrap_or_else(|| canonical.clone());

    let entry = ledger.record(
        canonical.clone(),
        canonical,
        title,
        None,
        has_code,
        default_score,
        None,
    );
    let formatted_block = format!(
        "--- BEGIN SOURCE [{} | {} | license: {}] ---\n{}\n--- END SOURCE [{}] ---",
        entry.id,
        entry.url,
        entry.license_label(),
        truncated,
        entry.id
    );
    let raw_bytes = truncated.len();
    Ok(FetchedSource {
        entry,
        formatted_block,
        raw_bytes,
        short_circuited: false,
    })
}

pub fn web_tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "gh_view",
                "description": "Read a GitHub repository overview, directory listing, raw file (with optional #Lstart-Lend line slice), issue/PR (#number), or commit diff (@sha). Records SPDX license metadata in the session ledger.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": {
                            "type": "string",
                            "description": "GitHub target such as 'owner/repo', 'owner/repo/src/lib.rs#L1-L80', 'owner/repo@tag/path', 'owner/repo#42', or 'owner/repo@commitsha'."
                        },
                        "prev_id": {
                            "type": "string",
                            "description": "Optional ID of an earlier source (e.g. 'S1') to score before fetching."
                        },
                        "prev_score": {
                            "type": "integer",
                            "description": "Optional salience score 0..3 for prev_id (0=unused/dead-end, 1=background, 2=retain reference, 3=critical)."
                        },
                        "prev_note": {
                            "type": "string",
                            "description": "Optional brief takeaway or license note for prev_id."
                        }
                    },
                    "required": ["target"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "web_read",
                "description": "Fetch a public HTTP/HTTPS documentation page or package shorthand ('crate:<name>[@ver]', 'docs:<crate>[::Item|/path]', 'pypi:<pkg>[@ver]', 'npm:<pkg>[@ver]'), stripping HTML boilerplate while preserving code blocks and recording SPDX license metadata.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "Public HTTP/HTTPS URL, or package shorthand such as 'crate:tokio', 'docs:tokio::sync::Mutex', 'pypi:fastapi', or 'npm:@types/node'."
                        },
                        "prev_id": {
                            "type": "string",
                            "description": "Optional earlier source ID (e.g. 'S1') to score."
                        },
                        "prev_score": {
                            "type": "integer",
                            "description": "Optional salience score 0..3 for prev_id."
                        },
                        "prev_note": {
                            "type": "string",
                            "description": "Optional concise note for prev_id."
                        }
                    },
                    "required": ["url"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "Search technical documentation on the web or search public GitHub repositories.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Concise technical search query."
                        },
                        "scope": {
                            "type": "string",
                            "enum": ["web", "github"],
                            "description": "Use 'github' to search GitHub repositories (with SPDX license info) or 'web' for general documentation search."
                        }
                    },
                    "required": ["query"]
                }
            }
        }
    ])
}

pub fn summarize_tool_args(raw_args: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw_args) {
        if let Some(t) = val
            .get("target")
            .or_else(|| val.get("url"))
            .or_else(|| val.get("query"))
            .and_then(Value::as_str)
        {
            return format!("{t:?}");
        }
    }
    let compact = raw_args.trim();
    if compact.chars().count() > 72 {
        let head: String = compact.chars().take(72).collect();
        format!("{head}...")
    } else {
        compact.to_string()
    }
}

fn apply_prev_annotation(args: &Value, ledger: &mut SourceLedger) {
    let Some(prev_id) = args.get("prev_id").and_then(Value::as_str) else {
        return;
    };
    let Some(score_u64) = args.get("prev_score").and_then(Value::as_u64) else {
        return;
    };
    if score_u64 <= 3 {
        let note = args
            .get("prev_note")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let _ = ledger.annotate(prev_id, score_u64 as u8, note);
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn unwrap_ddg_redirect_href(raw_href: &str) -> Option<String> {
    let decoded_amp = decode_html_entities(raw_href.trim());
    if let Some(uddg_idx) = decoded_amp.find("uddg=") {
        let after = &decoded_amp[uddg_idx + 5..];
        let end = after.find('&').unwrap_or(after.len());
        let target = percent_decode(&after[..end]);
        if target.starts_with(HTTP_SCHEME_PREFIX) || target.starts_with(HTTPS_SCHEME_PREFIX) {
            return Some(target);
        }
    }
    if (decoded_amp.starts_with(HTTP_SCHEME_PREFIX) || decoded_amp.starts_with(HTTPS_SCHEME_PREFIX))
        && !decoded_amp.contains(DDG_AD_MARKER)
    {
        return Some(decoded_amp);
    }
    None
}

pub fn parse_ddg_lite_results(html: &str, limit: usize) -> Vec<(String, String, String)> {
    let mut results = Vec::new();
    let mut rest = html;

    while results.len() < limit {
        let Some(cls_pos) = rest.find("result__a") else {
            break;
        };
        let before = &rest[..cls_pos];
        let tag_start = before.rfind("<a ").unwrap_or(cls_pos);
        let from_a = &rest[tag_start..];
        let Some(gt_pos) = from_a.find('>') else {
            break;
        };
        let a_attrs = &from_a[..gt_pos];
        let after_gt = &from_a[gt_pos + 1..];
        let Some(close_a) = after_gt.find("</a>") else {
            break;
        };

        let title = strip_html_preserving_code(&after_gt[..close_a]);
        let url_opt = a_attrs.find("href=\"").and_then(|h| {
            let after_h = &a_attrs[h + 6..];
            let end_q = after_h.find('"')?;
            unwrap_ddg_redirect_href(&after_h[..end_q])
        });

        let mut snippet = String::new();
        let after_title = &after_gt[close_a + 4..];
        let next_result_bound = after_title.find("result__a").unwrap_or(after_title.len());
        let window = &after_title[..next_result_bound];
        if let Some(snip_cls) = window.find("result__snippet") {
            let from_snip = &window[snip_cls..];
            if let Some(s_gt) = from_snip.find('>') {
                let s_body = &from_snip[s_gt + 1..];
                let s_end = s_body
                    .find("</a>")
                    .or_else(|| s_body.find("</div>"))
                    .or_else(|| s_body.find("</span>"))
                    .unwrap_or_else(|| floor_char_boundary(s_body, 320));
                snippet = strip_html_preserving_code(&s_body[..s_end]);
            }
        }

        if let Some(clean_url) = url_opt {
            if !title.is_empty() && !results.iter().any(|(_, u, _)| u == &clean_url) {
                results.push((title, clean_url, snippet));
            }
        }
        rest = after_title;
    }

    results
}

async fn search_github_repos(http: &Client, query: &str) -> Result<String> {
    let url = Url::parse_with_params(GH_SEARCH_REPOS_URL, &[("q", query), ("per_page", "6")])?;
    let val: Value = gh_get(http, url.as_str(), "application/vnd.github+json")
        .await?
        .json()
        .await?;

    let Some(items) = val.get("items").and_then(Value::as_array) else {
        return Ok("No GitHub repositories matched query.".to_string());
    };
    if items.is_empty() {
        return Ok("No GitHub repositories matched query.".to_string());
    }

    let mut out = format!("GitHub repository search results for '{query}':\n");
    for (idx, item) in items.iter().take(6).enumerate() {
        let full_name = item.get("full_name").and_then(Value::as_str).unwrap_or("");
        let desc = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("(no description)");
        let stars = item
            .get("stargazers_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let spdx = item
            .pointer("/license/spdx_id")
            .and_then(Value::as_str)
            .unwrap_or("UNSPECIFIED");
        out.push_str(&format!(
            "{}. gh:{} (stars: {}, license: {})\n   {}\n",
            idx + 1,
            full_name,
            stars,
            spdx,
            desc
        ));
    }
    Ok(out.trim_end().to_string())
}

async fn search_web_and_github(http: &Client, query: &str, scope: &str) -> Result<String> {
    if scope.eq_ignore_ascii_case("github") {
        return search_github_repos(http, query).await;
    }

    let client = external_http_client(http);
    let url = Url::parse_with_params(DDG_HTML_URL, &[("q", query)])?;
    if let Ok(resp) = client
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (compatible; colab-cli-rs)")
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(html) =
                read_response_text_capped(resp, MAX_EXTERNAL_HTML_DOWNLOAD_BYTES).await
            {
                let hits = parse_ddg_lite_results(&html, 6);
                if !hits.is_empty() {
                    let mut out = format!("Web search results for '{query}':\n");
                    for (idx, (title, link, snip)) in hits.into_iter().enumerate() {
                        out.push_str(&format!("{}. {} — {}\n", idx + 1, title, link));
                        if !snip.is_empty() {
                            out.push_str(&format!("   {}\n", snip));
                        }
                    }
                    return Ok(out.trim_end().to_string());
                }
            }
        }
    }

    search_github_repos(http, query).await
}

pub async fn execute_web_tool(
    http: &Client,
    tool_name: &str,
    raw_args: &str,
    ledger: &mut SourceLedger,
) -> (String, String) {
    let args: Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("Invalid JSON tool arguments: {e}");
            return (msg.clone(), msg);
        }
    };

    apply_prev_annotation(&args, ledger);

    match tool_name {
        "gh_view" => {
            let Some(raw_target) = args.get("target").and_then(Value::as_str) else {
                let msg = "Missing required 'target' parameter for gh_view.".to_string();
                return (msg.clone(), msg);
            };
            let normalized = if raw_target.starts_with("gh:")
                || raw_target.starts_with("@gh:")
                || raw_target.starts_with(HTTP_SCHEME_PREFIX)
                || raw_target.starts_with(HTTPS_SCHEME_PREFIX)
            {
                raw_target.to_string()
            } else {
                format!("gh:{}", raw_target.trim_start_matches('/'))
            };
            let Some(target) = GitHubTarget::parse(&normalized) else {
                let msg = format!(
                    "Could not parse GitHub target '{raw_target}'. Expected 'owner/repo', 'owner/repo/path#L1-L50', or 'owner/repo#123'."
                );
                return (msg.clone(), msg);
            };
            match fetch_github_target(
                http,
                &target,
                ledger,
                AUTONOMOUS_TOOL_MAX_BYTES,
                SCORE_REFERENCE,
                true,
            )
            .await
            {
                Ok(fetched) => {
                    let status = if fetched.short_circuited {
                        format!("[{}] skipped dead-end (0 B)", fetched.entry.id)
                    } else {
                        format!(
                            "[{} | license: {} | {} B] {}",
                            fetched.entry.id,
                            fetched.entry.license_label(),
                            fetched.raw_bytes,
                            fetched.entry.title
                        )
                    };
                    (fetched.formatted_block, status)
                }
                Err(e) => {
                    let msg = format!("gh_view error: {e}");
                    (msg.clone(), msg)
                }
            }
        }
        "web_read" => {
            let Some(url) = args.get("url").and_then(Value::as_str) else {
                let msg = "Missing required 'url' parameter for web_read.".to_string();
                return (msg.clone(), msg);
            };
            match fetch_url_target(
                http,
                url,
                ledger,
                AUTONOMOUS_TOOL_MAX_BYTES,
                SCORE_REFERENCE,
                true,
            )
            .await
            {
                Ok(fetched) => {
                    let status = if fetched.short_circuited {
                        format!("[{}] skipped dead-end (0 B)", fetched.entry.id)
                    } else {
                        format!(
                            "[{} | license: {} | {} B] {}",
                            fetched.entry.id,
                            fetched.entry.license_label(),
                            fetched.raw_bytes,
                            fetched.entry.title
                        )
                    };
                    (fetched.formatted_block, status)
                }
                Err(e) => {
                    let msg = format!("web_read error: {e}");
                    (msg.clone(), msg)
                }
            }
        }
        "web_search" => {
            let Some(query) = args.get("query").and_then(Value::as_str) else {
                let msg = "Missing required 'query' parameter for web_search.".to_string();
                return (msg.clone(), msg);
            };
            let scope = args.get("scope").and_then(Value::as_str).unwrap_or("web");
            match search_web_and_github(http, query, scope).await {
                Ok(text) => {
                    let line_count = text.lines().count().saturating_sub(1);
                    (text, format!("search ({scope}): {line_count} line(s)"))
                }
                Err(e) => {
                    let msg = format!("web_search error: {e}");
                    (msg.clone(), msg)
                }
            }
        }
        other => {
            let msg =
                format!("Unknown tool '{other}'. Supported tools: gh_view, web_read, web_search.");
            (msg.clone(), msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_shorthand_and_web_urls_with_line_ranges() {
        assert_eq!(
            GitHubTarget::parse("@gh:ggml-org/llama.cpp"),
            Some(GitHubTarget::RepoOverview {
                owner: "ggml-org".into(),
                repo: "llama.cpp".into(),
            })
        );
        assert_eq!(
            GitHubTarget::parse("gh:tokio-rs/tokio@v1.40.0/tokio/src/lib.rs#L12-L30"),
            Some(GitHubTarget::FileOrDir {
                owner: "tokio-rs".into(),
                repo: "tokio".into(),
                git_ref: Some("v1.40.0".into()),
                path: "tokio/src/lib.rs".into(),
                line_range: Some((12, 30)),
            })
        );
        let blob_url = concat!(
            "https",
            "://",
            "github",
            ".",
            "com",
            "/serde-rs/serde/blob/master/serde/src/lib.rs#L5-L15"
        );
        assert_eq!(
            GitHubTarget::parse(blob_url),
            Some(GitHubTarget::FileOrDir {
                owner: "serde-rs".into(),
                repo: "serde".into(),
                git_ref: Some("master".into()),
                path: "serde/src/lib.rs".into(),
                line_range: Some((5, 15)),
            })
        );
        let raw_url = concat!(
            "https",
            "://",
            "raw",
            ".",
            "githubusercontent",
            ".",
            "com",
            "/serde-rs/serde/master/serde/src/lib.rs#L1-L4"
        );
        assert_eq!(
            GitHubTarget::parse(raw_url),
            Some(GitHubTarget::FileOrDir {
                owner: "serde-rs".into(),
                repo: "serde".into(),
                git_ref: Some("master".into()),
                path: "serde/src/lib.rs".into(),
                line_range: Some((1, 4)),
            })
        );
        assert_eq!(
            GitHubTarget::parse("@gh:rust-lang/rust#12345"),
            Some(GitHubTarget::IssueOrPr {
                owner: "rust-lang".into(),
                repo: "rust".into(),
                number: 12345,
            })
        );
    }

    #[test]
    fn line_slicing_extracts_exact_numbered_span() {
        let sample = "line1\nline2\nline3\nline4\nline5\n";
        let sliced = slice_lines_numbered(sample, Some((2, 4)));
        assert_eq!(sliced, "   2 | line2\n   3 | line3\n   4 | line4");
    }

    #[test]
    fn html_stripper_removes_scripts_and_nav_while_preserving_code_blocks() {
        let html = r#"
            <html><nav>Skip Nav</nav><body>
            <h1>Runtime Docs</h1>
            <p>Start with <code>colab chat</code>:</p>
            <pre><code>fn demo() {
    println!("&lt;ready&gt;");
}</code></pre>
            <script>window.track();</script>
            </body></html>
        "#;
        let text = strip_html_preserving_code(html);
        assert!(!text.contains("Skip Nav"));
        assert!(!text.contains("window.track"));
        assert!(text.contains("## Runtime Docs"));
        assert!(text.contains("`colab chat`"));
        assert!(text.contains("println!(\"<ready>\");"));
        assert!(text.contains("```"));
    }

    #[test]
    fn source_ledger_enforces_license_floor_and_builds_eviction_breadcrumbs() {
        let mut ledger = SourceLedger::default();
        let mit_url = concat!(
            "https",
            "://",
            "github",
            ".",
            "com",
            "/demo/mit-lib/blob/main/src/a.rs"
        );
        let gpl_url = concat!(
            "https",
            "://",
            "github",
            ".",
            "com",
            "/demo/gpl-app/blob/main/src/b.rs"
        );

        let s1 = ledger.record(
            "gh:demo/mit-lib/src/a.rs",
            mit_url,
            "demo/mit-lib/src/a.rs",
            Some("MIT".into()),
            true,
            SCORE_BACKGROUND,
            None,
        );
        assert_eq!(s1.id, "S1");
        assert_eq!(s1.effective_score(), SCORE_BACKGROUND);

        let s2 = ledger.record(
            "gh:demo/gpl-app/src/b.rs",
            gpl_url,
            "demo/gpl-app/src/b.rs",
            Some("GPL-3.0".into()),
            true,
            SCORE_BACKGROUND,
            None,
        );
        assert_eq!(s2.id, "S2");
        assert_eq!(s2.effective_score(), SCORE_REFERENCE);

        let hits =
            ledger.ingest_inline_markers("Checked [S1: 3 | core trait definition] in detail.");
        assert_eq!(hits, 1);
        assert_eq!(ledger.get_by_id("S1").unwrap().score, SCORE_CRITICAL);

        let active_ctx = format!("--- BEGIN SOURCE [S1 | {mit_url} | license: MIT] ---");
        let crumbs = ledger.format_eviction_breadcrumbs(&active_ctx).unwrap();
        assert!(!crumbs.contains("[S1 "));
        assert!(crumbs.contains("[S2 | score 2/3 | license: GPL-3.0]"));
    }

    #[test]
    fn autonomous_url_validator_blocks_loopback_and_private_networks() {
        let pub_url = concat!("https", "://", "docs", ".", "rs", "/tokio/latest");
        let lo_ip = concat!("http", "://", "127.0.0.1:9931/props");
        let lo_host = concat!("http", "://", "localhost:8080/v1");
        let meta_ip = concat!("http", "://", "169.254.169.254/latest/meta-data");
        let lan_ip = concat!("http", "://", "192.168.1.10/admin");

        assert!(validate_autonomous_url(&Url::parse(pub_url).unwrap()).is_ok());
        assert!(validate_autonomous_url(&Url::parse(lo_ip).unwrap()).is_err());
        assert!(validate_autonomous_url(&Url::parse(lo_host).unwrap()).is_err());
        assert!(validate_autonomous_url(&Url::parse(meta_ip).unwrap()).is_err());
        assert!(validate_autonomous_url(&Url::parse(lan_ip).unwrap()).is_err());

        let mapped_lo = concat!("http", "://", "[::ffff:127.0.0.1]:9931/props");
        let mapped_meta = concat!("http", "://", "[::ffff:169.254.169.254]/latest");
        let cgnat = concat!("http", "://", "100.64.1.20/api");
        let creds_url = concat!("https", "://", "user:secret@docs.rs/tokio");
        assert!(validate_autonomous_url(&Url::parse(mapped_lo).unwrap()).is_err());
        assert!(validate_autonomous_url(&Url::parse(mapped_meta).unwrap()).is_err());
        assert!(validate_autonomous_url(&Url::parse(cgnat).unwrap()).is_err());
        assert!(validate_autonomous_url(&Url::parse(creds_url).unwrap()).is_err());

        // GitHub API path traversal defense
        assert!(GitHubTarget::parse("gh:torvalds/linux/../../../user/repos").is_none());
        assert!(GitHubTarget::parse("gh:../evil/repo").is_none());
        assert!(GitHubTarget::parse("gh:owner/repo@--bad-ref/src/lib.rs").is_none());

        // Multibyte UTF-8 boundary safety across 72-byte and 320-byte windows
        let utf8_args = "æøå—".repeat(40);
        let summary = summarize_tool_args(&utf8_args);
        assert!(summary.ends_with("..."));
        let ddg_host = concat!("duckduckgo", ".", "com");
        let pub_target = concat!("https", "%3A%2F%2F", "docs.rs%2Ftokio");
        let long_utf8_snip = "æøå—".repeat(120);
        let unclosed_ddg = format!(
            r#"<a class="result__a" href="//{ddg_host}/l/?uddg={pub_target}">Tokio</a><div class="result__snippet">{long_utf8_snip}"#
        );
        let parsed_ddg = parse_ddg_lite_results(&unclosed_ddg, 3);
        assert_eq!(parsed_ddg.len(), 1);
    }

    #[tokio::test]
    async fn autonomous_redirect_blocks_dns_rebinding_and_pins_resolved_ips() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.2:0").await.unwrap();
        let mock_public_addr = listener.local_addr().unwrap();
        let port = mock_public_addr.port();

        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let pkt = if path == "/rebind" {
                    "HTTP/1.1 302 Found\r\nLocation: http://rebind-internal.example/v1/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else if path == "/hop" {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://public-origin.example:{port}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\npinned-ok".to_string()
                };
                let _ = sock.write_all(pkt.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        fn test_forbidden(ip: IpAddr) -> bool {
            if ip == "127.0.0.2".parse::<IpAddr>().unwrap() {
                return false;
            }
            is_blocked_ip(ip)
        }

        let rebind_url =
            Url::parse(&format!("http://public-origin.example:{port}/rebind")).unwrap();
        let err = fetch_autonomous_response_inner(&rebind_url, test_forbidden, |host, p| {
            let pub_addr = SocketAddr::new("127.0.0.2".parse().unwrap(), p);
            async move {
                if host == "public-origin.example" {
                    Ok(vec![pub_addr])
                } else {
                    Ok(vec![SocketAddr::new("127.0.0.1".parse().unwrap(), 9931)])
                }
            }
        })
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("127.0.0.1"),
            "expected DNS rebinding redirect block, got: {err:#}"
        );

        let ok_url = Url::parse(&format!("http://public-origin.example:{port}/hop")).unwrap();
        let resp = fetch_autonomous_response_inner(&ok_url, test_forbidden, |_host, p| {
            let pub_addr = SocketAddr::new("127.0.0.2".parse().unwrap(), p);
            async move { Ok(vec![pub_addr]) }
        })
        .await
        .unwrap();
        assert_eq!(resp.text().await.unwrap(), "pinned-ok");
        srv.await.unwrap();
    }

    #[test]
    fn ddg_parser_and_autonomous_tool_dead_end_short_circuit_work_offline() {
        let encoded_target = concat!(
            "https",
            "%3A%2F%2F",
            "docs",
            ".",
            "rs",
            "%2Ftokio%2Flatest%2Ftokio%2F"
        );
        let ddg_host = concat!("duckduckgo", ".", "com");
        let sample_ddg = format!(
            r#"<div class="result"><a rel="nofollow" class="result__a" href="//{ddg_host}/l/?uddg={encoded_target}&amp;rut=abc">TokioCrate - Rust</a><a class="result__snippet">Async runtime for <b>Rust</b> applications.</a></div>"#
        );
        let hits = parse_ddg_lite_results(&sample_ddg, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "TokioCrate - Rust");
        assert_eq!(
            hits[0].1,
            concat!("https", "://", "docs", ".", "rs", "/tokio/latest/tokio/")
        );
        assert!(hits[0].2.contains("Async runtime for Rust applications."));

        let tools = web_tool_definitions();
        assert_eq!(tools.as_array().unwrap().len(), 3);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let http = Client::new();
            let mut ledger = SourceLedger::default();
            let dead_url = concat!(
                "https",
                "://",
                "github",
                ".",
                "com",
                "/demo/repo/blob/HEAD/old.rs"
            );
            ledger.record(
                "gh:demo/repo/old.rs",
                dead_url,
                "demo/repo/old.rs",
                Some("MIT".into()),
                true,
                SCORE_REFERENCE,
                None,
            );

            let args = json!({
                "target": "demo/repo/old.rs",
                "prev_id": "S1",
                "prev_score": 0,
                "prev_note": "deprecated v1 module"
            })
            .to_string();
            let (out, summary) = execute_web_tool(&http, "gh_view", &args, &mut ledger).await;
            assert!(out.contains("skipped dead-end"));
            assert!(summary.contains("skipped dead-end"));
            assert_eq!(ledger.get_by_id("S1").unwrap().score, SCORE_DEAD_END);

            let lo_args =
                json!({ "url": concat!("http", "://", "127.0.0.1:9931/props") }).to_string();
            let (lo_out, _) = execute_web_tool(&http, "web_read", &lo_args, &mut ledger).await;
            assert!(lo_out.contains("blocked private/loopback IP"));
        });
    }

    #[test]
    fn html_stripper_handles_numeric_entities_quoted_gt_and_pre_nesting() {
        let html = r#"
            <pre data-expr="a>b"><code>let q = &#x27;a&#x27;;
let s = &#34;ok&#34;; // &amp;lt;stay-escaped&amp;gt; and &#39no-semi</code></pre>
            <pre/>
            <p> Dash &#8212; clean   spacing </p>
        "#;
        let out = strip_html_preserving_code(html);
        assert!(
            out.contains("let q = 'a';"),
            "hex entity &#x27; should decode: {out}"
        );
        assert!(
            out.contains("let s = \"ok\";"),
            "decimal entity &#34; should decode: {out}"
        );
        assert!(
            out.contains("&lt;stay-escaped&gt;"),
            "single-pass must not double-decode &amp;lt;: {out}"
        );
        assert!(
            out.contains("'no-semi"),
            "unterminated numeric &#39 should decode: {out}"
        );
        assert!(
            !out.contains("b\">"),
            "quoted '>' inside attribute must not split tag: {out}"
        );
        assert!(
            out.contains("Dash \u{2014} clean spacing"),
            "self-closing <pre/> must not leave pre_depth stuck: {out}"
        );
    }

    #[test]
    fn parses_crate_docsrs_and_pypi_shorthands_and_web_urls() {
        assert_eq!(
            PackageTarget::parse("@crate:tokio"),
            Some(PackageTarget::Crate {
                name: "tokio".into(),
                version: None,
            })
        );
        assert_eq!(
            PackageTarget::parse("crate:serde-json@1.0.128"),
            Some(PackageTarget::Crate {
                name: "serde-json".into(),
                version: Some("1.0.128".into()),
            })
        );
        let crates_url = concat!("https", "://", "crates", ".", "io", "/crates/anyhow/1.0.89");
        assert_eq!(
            PackageTarget::parse(crates_url),
            Some(PackageTarget::Crate {
                name: "anyhow".into(),
                version: Some("1.0.89".into()),
            })
        );

        assert_eq!(
            PackageTarget::parse("@docs:tokio::sync::Mutex"),
            Some(PackageTarget::DocsRs {
                crate_name: "tokio".into(),
                version: None,
                item_path: Some("sync/Mutex".into()),
            })
        );
        assert_eq!(
            PackageTarget::parse("@docs:serde-json@1.0.128::Value"),
            Some(PackageTarget::DocsRs {
                crate_name: "serde-json".into(),
                version: Some("1.0.128".into()),
                item_path: Some("Value".into()),
            })
        );
        let docs_url = concat!(
            "https",
            "://",
            "docs",
            ".",
            "rs",
            "/reqwest/latest/reqwest/struct.ClientBuilder.html"
        );
        assert_eq!(
            PackageTarget::parse(docs_url),
            Some(PackageTarget::DocsRs {
                crate_name: "reqwest".into(),
                version: None,
                item_path: Some("struct.ClientBuilder.html".into()),
            })
        );

        assert_eq!(
            PackageTarget::parse("@pypi:fastapi==0.115.0"),
            Some(PackageTarget::PyPi {
                package: "fastapi".into(),
                version: Some("0.115.0".into()),
            })
        );
        let pypi_url = concat!("https", "://", "pypi", ".", "org", "/project/httpx/0.27.2/");
        assert_eq!(
            PackageTarget::parse(pypi_url),
            Some(PackageTarget::PyPi {
                package: "httpx".into(),
                version: Some("0.27.2".into()),
            })
        );

        assert!(PackageTarget::parse("@crate:../etc/passwd").is_none());
        assert!(PackageTarget::parse("@docs:tokio/../../secret").is_none());
        assert!(PackageTarget::parse("@pypi:../../bad").is_none());
    }

    #[test]
    fn docsrs_candidates_rustdoc_slicing_and_pypi_license_normalization_work_offline() {
        let type_cands = build_docsrs_candidate_urls("serde-json", None, Some("Value"));
        assert!(type_cands[0].ends_with("/serde-json/latest/serde_json/struct.Value.html"));
        assert!(type_cands[2].ends_with("/serde-json/latest/serde_json/enum.Value.html"));

        let fn_cands = build_docsrs_candidate_urls("tokio", Some("1.40.0"), Some("task/spawn"));
        assert!(fn_cands[0].ends_with("/tokio/1.40.0/tokio/task/spawn/index.html"));
        assert!(fn_cands[1].ends_with("/tokio/1.40.0/tokio/task/fn.spawn.html"));

        let rustdoc_html = r#"
            <html><body>
            <div class="topbar">Noise Topbar Menu</div>
            <nav class="sidebar">Sidebar Crate Links</nav>
            <section id="main-content" class="content">
                <h1>Struct Error</h1>
                <pre><code>pub struct Error { }</code></pre>
            </section>
            </body></html>
        "#;
        let sliced = strip_html_preserving_code(extract_rustdoc_main_section(rustdoc_html));
        assert!(!sliced.contains("Noise Topbar Menu"));
        assert!(!sliced.contains("Sidebar Crate Links"));
        assert!(sliced.contains("## Struct Error"));
        assert!(sliced.contains("pub struct Error"));

        let pep639 = json!({ "license_expression": "MIT OR Apache-2.0", "license": "ignored" });
        assert_eq!(extract_pypi_license(&pep639), "MIT OR Apache-2.0");

        let bloated_mit = json!({
            "license": "MIT License\n\nCopyright (c) 2026 Author\nPermission is hereby granted, free of charge, to any person..."
        });
        assert_eq!(extract_pypi_license(&bloated_mit), "MIT");

        let gpl_classifier = json!({
            "license": "UNKNOWN",
            "classifiers": ["License :: OSI Approved :: GNU General Public License v3 (GPLv3)"]
        });
        assert_eq!(extract_pypi_license(&gpl_classifier), "GPL-3.0");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let http = Client::new();
            let mut ledger = SourceLedger::default();
            ledger.record(
                "crate:tokio",
                concat!("https", "://", "crates", ".", "io", "/crates/tokio"),
                "crate:tokio@1.40.0",
                Some("MIT".into()),
                true,
                SCORE_DEAD_END,
                Some("already checked".into()),
            );
            let args = json!({ "url": "crate:tokio" }).to_string();
            let (out, summary) = execute_web_tool(&http, "web_read", &args, &mut ledger).await;
            assert!(out.contains("skipped dead-end"));
            assert!(summary.contains("skipped dead-end"));
        });
    }

    #[test]
    fn parses_npm_scoped_unscoped_urls_and_normalizes_licenses() {
        assert_eq!(
            PackageTarget::parse("@npm:zod"),
            Some(PackageTarget::Npm {
                package: "zod".into(),
                version: None,
            })
        );
        assert_eq!(
            PackageTarget::parse("npm:typescript@5.6.3"),
            Some(PackageTarget::Npm {
                package: "typescript".into(),
                version: Some("5.6.3".into()),
            })
        );
        assert_eq!(
            PackageTarget::parse("@npm:@types/node"),
            Some(PackageTarget::Npm {
                package: "@types/node".into(),
                version: None,
            })
        );
        assert_eq!(
            PackageTarget::parse("@npm:@types/node@22.7.5"),
            Some(PackageTarget::Npm {
                package: "@types/node".into(),
                version: Some("22.7.5".into()),
            })
        );
        assert_eq!(
            PackageTarget::parse("@npm:react@latest"),
            Some(PackageTarget::Npm {
                package: "react".into(),
                version: None,
            })
        );

        let npm_web_scoped = concat!(
            "https",
            "://",
            "www",
            ".",
            "npmjs",
            ".",
            "com",
            "/package/@tanstack/react-query/v/5.59.0"
        );
        assert_eq!(
            PackageTarget::parse(npm_web_scoped),
            Some(PackageTarget::Npm {
                package: "@tanstack/react-query".into(),
                version: Some("5.59.0".into()),
            })
        );

        let npm_reg_encoded = concat!(
            "https",
            "://",
            "registry",
            ".",
            "npmjs",
            ".",
            "org",
            "/@types%2Fnode/latest"
        );
        assert_eq!(
            PackageTarget::parse(npm_reg_encoded),
            Some(PackageTarget::Npm {
                package: "@types/node".into(),
                version: None,
            })
        );

        let npm_tarball = concat!(
            "https",
            "://",
            "registry",
            ".",
            "npmjs",
            ".",
            "org",
            "/zod/-/zod-3.23.8.tgz"
        );
        assert!(PackageTarget::parse(npm_tarball).is_none());
        assert!(PackageTarget::parse("@npm:../etc/passwd").is_none());
        assert!(PackageTarget::parse("@npm:@../bad/pkg").is_none());
        assert!(PackageTarget::parse("@npm:@types/../bad").is_none());

        assert_eq!(extract_npm_license(&json!({ "license": "MIT" })), "MIT");
        assert_eq!(
            extract_npm_license(&json!({ "license": { "type": "ISC" } })),
            "ISC"
        );
        assert_eq!(
            extract_npm_license(&json!({
                "licenses": [{ "type": "MIT" }, { "type": "Apache-2.0" }]
            })),
            "MIT OR Apache-2.0"
        );
        assert!(requires_license_notice(Some("UNLICENSED")));
        assert!(requires_license_notice(Some("SEE LICENSE IN LICENSE.md")));
        assert!(!requires_license_notice(Some("MIT")));
    }
}
