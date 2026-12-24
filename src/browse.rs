#![allow(dead_code)]

mod github;
mod ledger;
mod net;
mod package_fetch;
mod package_target;
mod tools;

#[cfg(test)]
mod tests;

pub use self::github::{fetch_github_target, GitHubTarget};
pub use self::ledger::{requires_license_notice, SourceEntry, SourceLedger};
pub(crate) use self::net::is_blocked_ip;
pub use self::net::{
    decode_html_entities, parse_line_range, slice_lines_numbered, strip_html_preserving_code,
    truncate_utf8_bytes, validate_autonomous_url,
};
pub use self::package_fetch::{
    extract_npm_license, extract_pypi_license, extract_rustdoc_main_section, fetch_package_target,
};
pub use self::package_target::{build_docsrs_candidate_urls, PackageTarget};
pub use self::tools::{
    execute_web_tool, fetch_url_target, parse_ddg_lite_results, summarize_tool_args,
    unwrap_ddg_redirect_href, web_tool_definitions,
};

use self::github::gh_get;
#[cfg(test)]
use self::net::fetch_autonomous_response_inner;
use self::net::{
    external_http_client, fetch_autonomous_response_pinned, floor_char_boundary, percent_decode,
    read_response_text_capped,
};

const MAX_EXTERNAL_HTML_DOWNLOAD_BYTES: usize = 512 * 1024;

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

#[derive(Debug, Clone)]
pub struct FetchedSource {
    pub entry: SourceEntry,
    pub formatted_block: String,
    pub raw_bytes: usize,
    pub short_circuited: bool,
}
