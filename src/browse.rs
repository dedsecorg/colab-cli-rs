#![allow(dead_code)]

use anyhow::{anyhow, bail, Context, Result};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::IpAddr;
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
const DDG_HTML_URL: &str = concat!("https", "://", "html", ".", "duckduckgo", ".", "com", "/html/");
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
        "NOASSERTION" | "NONE" | "OTHER" | "UNKNOWN" | "UNSPECIFIED"
    ) {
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
        let key = format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase());
        self.repo_licenses.get(&key).cloned()
    }

    pub fn cache_repo_license(&mut self, owner: &str, repo: &str, spdx: &str) {
        let key = format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase());
        self.repo_licenses.insert(key, spdx.to_string());
    }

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

        surviving.sort_by(|a, b| b.effective_score().cmp(&a.effective_score()));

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
                (r.trim_end_matches(".git"), Some(rf.to_string()))
            }
            _ => (repo_and_ref.trim_end_matches(".git"), None),
        };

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
                if rf.len() >= 7 && rf.len() <= 40 && rf.chars().all(|c| c.is_ascii_hexdigit()) {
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

        let line_range = frag.and_then(parse_line_range);
        Some(Self::FileOrDir {
            owner: owner.to_string(),
            repo: repo.to_string(),
            git_ref,
            path: subpath.to_string(),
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
            "commit" if segs.len() >= 4 => Some(Self::Commit {
                owner,
                repo,
                sha: segs[3].to_string(),
            }),
            "blob" | "tree" if segs.len() >= 4 => {
                let git_ref = Some(segs[3].to_string());
                let path = if segs.len() > 4 {
                    segs[4..].join("/")
                } else {
                    String::new()
                };
                if path.is_empty() {
                    Some(Self::RepoOverview { owner, repo })
                } else {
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
        let (git_ref, path) =
            if segs.len() >= 6 && segs[2] == "refs" && matches!(segs[3], "heads" | "tags") {
                (Some(segs[4].to_string()), segs[5..].join("/"))
            } else {
                (Some(segs[2].to_string()), segs[3..].join("/"))
            };
        if path.is_empty() {
            return None;
        }
        Some(Self::FileOrDir {
            owner,
            repo,
            git_ref,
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

pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (
        format!("{}\n\n[... truncated at {} bytes ...]", &text[..cut], cut),
        true,
    )
}

pub fn validate_autonomous_url(url: &Url) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!(
            "Unsupported URL scheme '{}': only http and https are allowed.",
            url.scheme()
        );
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL is missing a valid host."))?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();

    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        bail!("Autonomous web tool blocked local/internal host '{host}'.");
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        let blocked = match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.octets()[0] == 0
            }
            IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (seg0 & 0xfe00) == 0xfc00
                    || (seg0 & 0xffc0) == 0xfe80
            }
        };
        if blocked {
            bail!("Autonomous web tool blocked private/loopback IP '{ip}'.");
        }
    }
    Ok(())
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

        let semi_opt = after
            .as_bytes()
            .iter()
            .take(33)
            .position(|&b| b == b';');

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

fn external_http_client(fallback: &Client) -> &Client {
    static EXT_CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    EXT_CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(15))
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
        .header("User-Agent", "colab-cli-rs")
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
        let body = resp.text().await.unwrap_or_default();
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
                Ok(r) => r.text().await.unwrap_or_default(),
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
            let base_contents = format!("{GH_API_BASE}/repos/{owner}/{repo}/contents/{path}");
            let api_url = match git_ref {
                Some(rf) => Url::parse_with_params(&base_contents, &[("ref", rf.as_str())])?
                    .to_string(),
                None => base_contents,
            };
            let resp = gh_get(http, &api_url, "application/vnd.github.raw+json").await?;
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let text = resp.text().await?;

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
            let diff = gh_get(
                http,
                &format!("{GH_API_BASE}/repos/{owner}/{repo}/commits/{sha}"),
                "application/vnd.github.diff",
            )
            .await?
            .text()
            .await?;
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

    let parsed =
        Url::parse(raw_url.trim()).with_context(|| format!("Invalid URL '{raw_url}'"))?;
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

    let client = external_http_client(http);
    let resp = client
        .get(parsed.clone())
        .header("User-Agent", "colab-cli-rs")
        .send()
        .await
        .with_context(|| format!("HTTP GET failed for {canonical}"))?;

    if !resp.status().is_success() {
        bail!("HTTP {} fetching {}", resp.status(), canonical);
    }

    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw_text = resp.text().await?;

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
                "description": "Fetch a public HTTP/HTTPS documentation page or technical article, stripping HTML boilerplate while preserving code blocks.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "Public HTTP or HTTPS URL to read."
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
    if compact.len() > 72 {
        format!("{}...", &compact[..72])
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
    if decoded_amp.starts_with(HTTP_SCHEME_PREFIX) || decoded_amp.starts_with(HTTPS_SCHEME_PREFIX) {
        if !decoded_amp.contains(DDG_AD_MARKER) {
            return Some(decoded_amp);
        }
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
                    .unwrap_or(s_body.len().min(320));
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
            if let Ok(html) = resp.text().await {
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
            let msg = format!(
                "Unknown tool '{other}'. Supported tools: gh_view, web_read, web_search."
            );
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
        assert!(out.contains("let q = 'a';"), "hex entity &#x27; should decode: {out}");
        assert!(out.contains("let s = \"ok\";"), "decimal entity &#34; should decode: {out}");
        assert!(out.contains("&lt;stay-escaped&gt;"), "single-pass must not double-decode &amp;lt;: {out}");
        assert!(out.contains("'no-semi"), "unterminated numeric &#39 should decode: {out}");
        assert!(!out.contains("b\">"), "quoted '>' inside attribute must not split tag: {out}");
        assert!(out.contains("Dash \u{2014} clean spacing"), "self-closing <pre/> must not leave pre_depth stuck: {out}");
    }
}