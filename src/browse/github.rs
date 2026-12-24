use anyhow::{bail, Context, Result};
use reqwest::{Client, Url};
use serde_json::Value;

use super::*;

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

fn github_auth_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) async fn gh_get(
    http: &Client,
    api_url: &str,
    accept: &str,
) -> Result<reqwest::Response> {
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
