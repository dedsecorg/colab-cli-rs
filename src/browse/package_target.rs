use reqwest::Url;

use super::*;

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
