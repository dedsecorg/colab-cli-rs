use super::*;
use reqwest::{Client, Url};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};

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

    let hits = ledger.ingest_inline_markers("Checked [S1: 3 | core trait definition] in detail.");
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

    let rebind_url = Url::parse(&format!("http://public-origin.example:{port}/rebind")).unwrap();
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

        let lo_args = json!({ "url": concat!("http", "://", "127.0.0.1:9931/props") }).to_string();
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
