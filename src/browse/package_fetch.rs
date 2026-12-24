use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

use super::*;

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
