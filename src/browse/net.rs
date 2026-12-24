use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;
use std::time::Duration;

use super::*;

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

pub(super) fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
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

pub(super) async fn fetch_autonomous_response_inner<F, Fut>(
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

pub(super) async fn fetch_autonomous_response_pinned(url: &Url) -> Result<reqwest::Response> {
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

pub(super) async fn read_response_text_capped(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String> {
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

pub(super) fn external_http_client(fallback: &Client) -> &Client {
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

pub(super) fn percent_decode(input: &str) -> String {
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
