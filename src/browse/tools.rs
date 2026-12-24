use anyhow::{bail, Context, Result};
use reqwest::{Client, Url};
use serde_json::{json, Value};

use super::*;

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
