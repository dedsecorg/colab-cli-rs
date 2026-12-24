use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn parses_toolchain_and_package_specs_while_blocking_shell_injection() {
    let zig = ToolchainSpec::parse("zig@latest").unwrap();
    assert_eq!(zig.kind, ToolchainKind::Zig);
    assert_eq!(zig.to_ctl_arg(), "zig@latest");

    let rust_pin = ToolchainSpec::parse("rust@1.85.0").unwrap();
    assert_eq!(rust_pin.to_ctl_arg(), "rust@1.85.0");

    let c_zig = ToolchainSpec::parse("c").unwrap();
    assert_eq!(c_zig.to_ctl_arg(), "c@zig");

    assert!(ToolchainSpec::parse("zig@0.14.0;rm -rf /").is_err());
    assert!(ToolchainSpec::parse("rust@../bad").is_err());

    assert_eq!(
        PadPackageSpec::parse("@crate:rayon").unwrap(),
        PadPackageSpec::CargoAdd("rayon".into())
    );
    assert_eq!(
        PadPackageSpec::parse("binstall:ripgrep").unwrap(),
        PadPackageSpec::CargoBinstall("ripgrep".into())
    );
    assert_eq!(
        PadPackageSpec::parse("npm:@types/node@22").unwrap(),
        PadPackageSpec::NpmInstall("@types/node@22".into())
    );
    assert_eq!(
        PadPackageSpec::parse("pypi:httpx@0.27.2").unwrap(),
        PadPackageSpec::UvPipInstall("httpx==0.27.2".into())
    );
    let gh = PadPackageSpec::parse("gh:ggml-org/llama.cpp@b5000").unwrap();
    assert!(gh.to_shell_snippet().contains("--depth 1 --branch 'b5000'"));

    assert!(PadPackageSpec::parse("crate:bad;whoami").is_err());
    assert!(PadPackageSpec::parse("npm:--eval=evil").is_err());
    assert!(PadPackageSpec::parse("binstall:--root=/tmp").is_err());
    assert!(PadPackageSpec::parse("gh:owner/repo@--upload-pack=evil").is_err());
    assert!(ToolchainSpec::parse("rust@--help").is_err());
    assert_eq!(generate_pad_bridge_token().len(), 64);
    let utf8_pad_args = "æøå—".repeat(40);
    assert!(summarize_pad_tool_args(&utf8_pad_args).ends_with("..."));
    assert!(validate_safe_rel_path("../etc/passwd").is_err());
    assert!(validate_safe_rel_path("/abs/path").is_err());
    assert_eq!(
        validate_safe_rel_path("./sub\\main.zig").unwrap(),
        "sub/main.zig"
    );
}

#[test]
fn parses_pad_repl_commands_and_builds_throttled_shell_commands() {
    assert!(PadReplCommand::parse("/paste").is_none());
    assert_eq!(
        PadReplCommand::parse("/pad").unwrap().unwrap(),
        PadReplCommand::Status
    );
    assert_eq!(
        PadReplCommand::parse("/pad auto on --save")
            .unwrap()
            .unwrap(),
        PadReplCommand::Auto {
            enable: Some(true),
            save: true,
        }
    );
    assert_eq!(
        PadReplCommand::parse("/pad init cuda gpu_bench")
            .unwrap()
            .unwrap(),
        PadReplCommand::Init {
            template: PadTemplate::Cuda,
            name: Some("gpu_bench".into()),
        }
    );

    let run_cmd = PadReplCommand::parse("/pad run --win --pull cargo build --release")
        .unwrap()
        .unwrap();
    assert_eq!(
        run_cmd,
        PadReplCommand::Run {
            command: "cargo build --release".into(),
            windows_target: true,
            auto_pull: true,
        }
    );

    let shell =
        build_pad_run_shell_cmd_for_arch("cargo build --release", Some("demo"), true, "x86_64")
            .unwrap();
    assert!(shell.contains("CARGO_BUILD_TARGET='x86_64-pc-windows-gnu'"));
    assert!(shell.contains("nice -n 10"));
    assert!(shell.contains("flock -s /content/scratch/.toolchains/.lock"));

    let arm_shell =
        build_pad_run_shell_cmd_for_arch("cargo build --release", Some("demo"), true, "aarch64")
            .unwrap();
    assert!(arm_shell.contains("CARGO_BUILD_TARGET='aarch64-pc-windows-gnullvm'"));
    assert!(arm_shell.contains("COLAB_PAD_ZIG_WIN_TARGET='aarch64-windows-gnu'"));
    assert_eq!(
        resolve_pad_windows_arch_from(Some("arm64"), "x86_64"),
        "aarch64"
    );
    assert_eq!(resolve_pad_windows_arch_from(None, "aarch64"), "aarch64");
    assert_eq!(resolve_pad_windows_arch_from(None, "x86_64"), "x86_64");

    let cuda_init = build_pad_init_shell_cmd(PadTemplate::Cuda, Some("ktest")).unwrap();
    assert!(cuda_init.contains("kernel.cu"));
    assert!(cuda_init.contains("-arch=native"));

    let warm = build_autowarm_shell_cmd();
    assert!(warm.contains("nohup flock -n /content/scratch/.toolchains/.lock nice -n 15"));

    let ctl = generate_remote_pad_ctl_script();
    assert!(!ctl.contains("__ZIG_IDX__"));
    assert!(!ctl.contains("__PAD_CTL_REV__"));
    assert!(!ctl.contains("__ZIG_CDN_FASTLY__"));
    assert!(ctl.contains(CURRENT_PAD_CTL_REV));
    assert!(ctl.contains("ziglang.freetls.fastly.net"));
    assert!(ctl.contains("sha256sum -c -"));
    assert!(ctl.contains("cargo-binstall"));
    assert!(ctl.contains("zig-cc-win"));
    assert!(ctl.contains("# pad-ctl-v8"));
    assert!(ctl.contains(":libsynchronization.a"));
}

#[test]
fn local_sync_walker_skips_heavy_build_bloat_directories() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::create_dir_all(dir.path().join("target").join("debug")).unwrap();
    fs::create_dir_all(dir.path().join("node_modules").join("pkg")).unwrap();
    fs::create_dir_all(dir.path().join(".venv").join("lib")).unwrap();

    fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"demo\"").unwrap();
    fs::write(dir.path().join("src").join("main.rs"), "fn main() {}").unwrap();
    fs::write(
        dir.path().join("target").join("debug").join("huge.rlib"),
        "bloat",
    )
    .unwrap();
    fs::write(
        dir.path().join("node_modules").join("pkg").join("index.js"),
        "bloat",
    )
    .unwrap();
    fs::write(
        dir.path().join(".venv").join("lib").join("site.py"),
        "bloat",
    )
    .unwrap();

    let files = collect_local_sync_files(dir.path(), 1024 * 1024).unwrap();
    let rels: Vec<&str> = files.iter().map(|(r, _, _)| r.as_str()).collect();
    assert_eq!(rels, vec!["Cargo.toml", "src/main.rs"]);
}

#[test]
fn bridge_transport_and_multiline_slash_split_work_offline() {
    let split = split_multiline_leading_slash_cmd(
        "/pad auto on\nWrite a standalone Zig CLI in src/fast_hash.zig",
    )
    .unwrap();
    assert_eq!(split.0, "/pad auto on");
    assert_eq!(split.1, "Write a standalone Zig CLI in src/fast_hash.zig");
    assert_eq!(
        expand_chat_command_batch("/update auto on; /update status"),
        vec!["/update auto on", "/update status"]
    );
    assert!(split_multiline_leading_slash_cmd("/system line1\nline2").is_none());
    let launch = build_remote_bridge_launch_cmd(9932, "abc123def");
    assert!(!launch.contains('"'));
    assert!(!launch.contains('='));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.contains("x-colab-pad-token: secret123") || req.contains("X-Colab-Pad-Token: secret123"));
                let body = if req.starts_with("GET /health") {
                    json!({"status": "ok", "ready": true}).to_string()
                } else {
                    json!({
                        "code": 0,
                        "stdout_b64": B64_STD.encode(b"0.17.1\n"),
                        "stderr_b64": ""
                    })
                    .to_string()
                };
                let pkt = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(pkt.as_bytes()).await.unwrap();
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let ep = format!("http://127.0.0.1:{port}");
        assert!(is_pad_bridge_healthy(&http, &ep, "secret123").await);

        let tx = PadTransport::Bridge {
            session_name: "coder-lab".into(),
            http,
            endpoint: ep,
            token: "secret123".into(),
        };
        let out = tx.exec_bash_captured("zig version", None, 10).await.unwrap();
        assert_eq!(out.code, 0);
        assert_eq!(out.stdout.trim(), "0.17.1");
        srv_task.await.unwrap();
    });
}

#[test]
fn emoji_filter_and_local_win_exec_work_cleanly() {
    assert_eq!(validate_safe_rel_path(".").unwrap(), "");
    assert_eq!(validate_safe_rel_path("./").unwrap(), "");
    assert_eq!(validate_safe_rel_path("a/./b").unwrap(), "a/b");

    let check = char::from_u32(0x2705).unwrap();
    let rocket = char::from_u32(0x1F680).unwrap();
    let warn_sym = char::from_u32(0x26A0).unwrap();
    let vs16 = char::from_u32(0xFE0F).unwrap();

    let dirty = format!(
        "{check} Done — æøå ÆØÅ | box: ┌─┼─┐ | arrow: → | math: ≠ ≤ {warn_sym}{vs16} fast {rocket}"
    );
    let cleaned = strip_emojis(&dirty);
    assert!(!cleaned.contains(check));
    assert!(!cleaned.contains(rocket));
    assert!(!cleaned.contains(warn_sym));
    assert!(cleaned.starts_with("Done — æøå ÆØÅ"));
    assert!(cleaned.contains("┌─┼─┐"));
    assert!(cleaned.contains("→"));
    assert!(cleaned.contains("≠ ≤ fast"));

    let mut tf = EmojiStreamFilter::new();
    let mut cf = EmojiStreamFilter::new();
    let mut sse_only_emoji = json!({
        "choices": [{ "delta": { "content": check.to_string() } }]
    });
    filter_sse_chunk_emojis(&mut sse_only_emoji, &mut tf, &mut cf);
    assert!(sse_only_emoji["choices"][0]["delta"]["content"].is_null());

    let dir = tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (report, summary) = execute_win_tool(
            None,
            dir.path(),
            r#"{"command":"echo colab_win_ok","workdir":"."}"#,
        )
        .await;
        assert!(summary.contains("exit 0"), "unexpected summary: {summary}");
        assert!(
            report.contains("colab_win_ok"),
            "unexpected report: {report}"
        );
    });
}

#[test]
fn ffi_win_shims_keepalive_creds_and_push_manifest_work_offline() {
    let ctl = generate_remote_pad_ctl_script();
    assert!(ctl.contains("# pad-ctl-v8"));
    assert!(ctl.contains("zig-cxx-win"));
    assert!(ctl.contains("is_no_link"));
    assert!(ctl.contains("resolve_user_archive"));
    assert!(ctl.contains("archive_needs_cxx"));
    assert!(ctl.contains("x86_64-w64-mingw32-g++"));
    assert!(ctl.contains("aarch64-w64-mingw32-g++"));

    let win_sh =
        build_pad_run_shell_cmd_for_arch("cargo build --release", Some("demo"), true, "x86_64")
            .unwrap();
    assert!(
        win_sh.contains("CXX_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-cxx-win'")
    );
    assert!(win_sh
        .contains("RANLIB_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-ranlib'"));

    let schema = win_tool_definitions();
    assert!(schema[0]["function"]["parameters"]["properties"]["sync_to_pad"].is_object());
    assert!(summarize_win_tool_args(
        r#"{"command":"dir","sync_from_pad":true,"sync_to_pad":true}"#
    )
    .contains("sync=pull+push"));

    update_live_session_creds(
        "coder-lab",
        "https://old.example",
        "https://new.example",
        "tok_v2",
    );
    assert_eq!(
        resolve_live_creds_for_url("https://old.example", "tok_v1"),
        ("https://new.example".to_string(), "tok_v2".to_string())
    );

    let tmp = tempdir().unwrap();
    let pad_dir = tmp.path().join(".colab").join("pad");
    fs::create_dir_all(pad_dir.join("sub").join("target")).unwrap();
    fs::write(pad_dir.join("sub").join("input.txt"), b"payload-123").unwrap();
    fs::write(pad_dir.join("sub").join("app.exe"), b"MZ\x90\x00").unwrap();
    fs::write(pad_dir.join("sub").join("linux_bin"), b"\x7fELF\x02\x01").unwrap();
    fs::write(
        pad_dir.join("sub").join("target").join("ignored.rs"),
        b"// skip",
    )
    .unwrap();

    let (entries, total) = collect_local_pad_push_entries(&pad_dir, &pad_dir.join("sub")).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "sub/input.txt");
    assert_eq!(total, 11);
}

#[test]
fn multi_command_chat_queue_and_win_repl_parse_cleanly() {
    // 1. Exact 3-line transcript paste that previously threw os error 123
    let batch = expand_chat_command_batch("/transcript torture-v052\n/clear\n/resume torture-v052");
    assert_eq!(
        batch,
        vec!["/transcript torture-v052", "/clear", "/resume torture-v052"]
    );

    // 2. Single-line `;` and `&&` chaining + preserving semicolons in prose & shell commands
    let inline = expand_chat_command_batch("/emoji on; Reply with rockets; keep it short");
    assert_eq!(
        inline,
        vec!["/emoji on", "Reply with rockets; keep it short"]
    );

    let chained = expand_chat_command_batch("/emoji off && /hops 20 && /win status");
    assert_eq!(chained, vec!["/emoji off", "/hops 20", "/win status"]);

    let shell_safe = expand_chat_command_batch(
        "/pad run cd rust_crc && cargo test; echo done ;; /win pull rust_crc",
    );
    assert_eq!(
        shell_safe,
        vec![
            "/pad run cd rust_crc && cargo test; echo done",
            "/win pull rust_crc"
        ]
    );

    // 3. Interleaved slash commands + multi-line prompts + fenced code & C `for (;;)` safety
    let interleaved = expand_chat_command_batch(
        "/emoji on\nLine 1\nLine 2\n/emoji off\nExplain `for (;;) { break; }`:\n```\n/clear\n/transcript nope\n```",
    );
    assert_eq!(interleaved.len(), 4);
    assert_eq!(interleaved[0], "/emoji on");
    assert_eq!(interleaved[1], "Line 1\nLine 2");
    assert_eq!(interleaved[2], "/emoji off");
    assert!(interleaved[3].contains("/clear\n/transcript nope"));

    // 4. WinReplCommand parser coverage
    assert_eq!(
        WinReplCommand::parse("/win status").unwrap().unwrap(),
        WinReplCommand::Status
    );
    assert_eq!(
        WinReplCommand::parse("/win timeout 300 --save")
            .unwrap()
            .unwrap(),
        WinReplCommand::Timeout {
            secs: Some(300),
            save: true
        }
    );
    assert_eq!(
        WinReplCommand::parse("/win run --pull --root --workdir demo --timeout 90 .\\app.exe arg1")
            .unwrap()
            .unwrap(),
        WinReplCommand::Run {
            pull_before: true,
            push_after: false,
            root_mode: true,
            workdir: Some("demo".to_string()),
            timeout_secs: Some(90),
            command: ".\\app.exe arg1".to_string(),
        }
    );
    assert_eq!(
        DevReplCommand::parse("/dev status").unwrap().unwrap(),
        DevReplCommand::Status
    );
    assert_eq!(
        DevReplCommand::parse("/dev root on --save")
            .unwrap()
            .unwrap(),
        DevReplCommand::Root {
            enable: Some(true),
            save: true,
        }
    );

    let dir = tempdir().unwrap();
    fs::write(dir.path().join("root_marker.txt"), "root_ok").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (blocked_rep, _) = execute_win_tool_with_options(
            None,
            dir.path(),
            r#"{"command":"echo test","root":true}"#,
            30,
            false,
        )
        .await;
        assert!(blocked_rep.contains("root=true is disabled"));

        let (ok_rep, ok_sum) = execute_win_tool_with_options(
            None,
            dir.path(),
            r#"{"command":"if (Test-Path root_marker.txt) { Write-Output 'ROOT_MARKER_FOUND' }","root":true}"#,
            30,
            true,
        )
        .await;
        assert!(ok_sum.contains("exit 0"), "unexpected summary: {ok_sum}");
        assert!(ok_rep.contains("ROOT_MARKER_FOUND"), "unexpected report: {ok_rep}");

        let flood = vec![b'x'; 64 * 1024];
        let cursor = std::io::Cursor::new(flood);
        let capped = read_pipe_capped(Some(cursor), 4096).await;
        assert_eq!(capped.len(), 4096);
    });
}

#[test]
fn loopback_only_bridge_enforces_authority_and_ssh_pgid_supervisor_works_offline() {
    assert!(is_local_loopback_bridge_endpoint("http://127.0.0.1:51234"));
    assert!(is_local_loopback_bridge_endpoint("http://[::1]:51234"));
    assert!(!is_local_loopback_bridge_endpoint(
        "https://127.0.0.1:51234"
    ));
    assert!(!is_local_loopback_bridge_endpoint(
        "https://8080-m-s-demo.prod.r.colab.dev/_proxy/9932"
    ));
    assert!(!is_local_loopback_bridge_endpoint(
        "http://127.0.0.1:9932@evil.example/exec"
    ));
    assert!(!is_local_loopback_bridge_endpoint("http://127.0.0.1"));

    assert_eq!(
        PadTransportPreference::parse_value(None),
        PadTransportPreference::Auto
    );
    assert_eq!(
        PadTransportPreference::parse_value(Some("ssh")),
        PadTransportPreference::Ssh
    );
    assert_eq!(
        PadTransportPreference::parse_value(Some("mux-bridge")),
        PadTransportPreference::Bridge
    );
    assert_eq!(
        PadTransportPreference::parse_value(Some("KERNEL")),
        PadTransportPreference::Kernel
    );

    let sup_cmd = build_supervised_ssh_remote_cmd("(sleep 300 & wait)", 10);
    assert!(sup_cmd.starts_with("exec python3 -u -c 'import base64,sys;"));
    assert!(sup_cmd.ends_with(" 10"));
    let (_, tail) = sup_cmd
        .split_once("exec(base64.b64decode(sys.argv[1]))' ")
        .unwrap();
    let argv_tail: Vec<&str> = tail.split(' ').collect();
    assert_eq!(argv_tail.len(), 3);
    assert_eq!(
        B64_STD.decode(argv_tail[0]).unwrap(),
        SSH_PGID_SUPERVISOR_PY.as_bytes()
    );
    assert_eq!(B64_STD.decode(argv_tail[1]).unwrap(), b"(sleep 300 & wait)");
    assert_eq!(argv_tail[2], "10");
    assert!(!SSH_PGID_SUPERVISOR_PY.contains("sys.argv[1]"));
    assert!(SSH_PGID_SUPERVISOR_PY.contains("base64.b64decode(sys.argv[2])"));
    assert!(SSH_PGID_SUPERVISOR_PY.contains("float(sys.argv[3])"));
    assert!(SSH_PGID_SUPERVISOR_PY.contains("start_new_session=True"));
    assert!(SSH_PGID_SUPERVISOR_PY.contains("os.killpg(p.pid, signal.SIGKILL)"));
    assert!(SSH_PGID_SUPERVISOR_PY.contains("poller.register(1, 0)"));
    assert!(SSH_PGID_SUPERVISOR_PY.contains("sys.exit(124)"));

    let kpy = build_kernel_exec_python_code("echo kernel_ok", None, 12);
    assert!(
        kpy.contains("if '_COLAB_PAD_CTL_BYTES' in globals() and not os.path.isfile(_ctl_dst):")
    );
    assert!(kpy.contains("os.replace(_ctl_tmp, _ctl_dst)"));
    assert!(kpy.contains("\ntry:\n    _out_b, _err_b = _p.communicate("));
    assert!(kpy.contains("\nexcept subprocess.TimeoutExpired:\n    try:\n        os.killpg("));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let http = Client::builder().no_proxy().build().unwrap();
        assert!(
            !is_pad_bridge_healthy(&http, "https://evil.example/_proxy/9932", "pad_tok_xyz").await
        );
        let bad_tx = PadTransport::Bridge {
            session_name: "tampered".into(),
            http,
            endpoint: "https://evil.example/_proxy/9932".into(),
            token: "pad_tok_xyz".into(),
        };
        let err = bad_tx
            .exec_bash_captured("id", None, 5)
            .await
            .expect_err("non-loopback bridge must fail closed without network request");
        assert!(err.to_string().contains("non-loopback"));
    });
}

#[test]
fn persisted_pad_state_warm_kernel_and_pgid_cleanup_work_offline() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    // 1. PGID BaseException cleanup + quiet non-blocking flock check
    let kpy = build_kernel_exec_python_code("sleep 10", None, 5);
    assert!(kpy
        .contains("\nexcept BaseException:\n    try:\n        os.killpg(_p.pid, signal.SIGKILL)"));
    let run_sh = build_pad_run_shell_cmd_for_arch("uname -a", None, false, "x86_64").unwrap();
    assert!(run_sh.contains("! flock -n -s /content/scratch/.toolchains/.lock true"));

    // 2. BOM-safe locked PadBridgeLocalState persistence, poisoned endpoint rejection, & URL-change invalidation
    let tmp = tempfile::tempdir().unwrap();
    let state_path = bridge_state_file_path_in(tmp.path(), "bench-vm");
    let bom_seed = "\u{feff}{\"session\":\"bench-vm\",\"endpoint\":\"http://127.0.0.1:51234\",\"token\":\"0123456789abcdef0123456789abcdef\",\"runtime_url\":\"https://8080-old.colab.dev\",\"pad_kernel_id\":\"kid-old\",\"pad_session_id\":\"sid-old\",\"ctl_rev\":\"pad-ctl-v8 (rev 11)\"}";
    let bom_seed = bom_seed.replace("pad-ctl-v8 (rev 11)", CURRENT_PAD_CTL_REV);
    fs::write(&state_path, bom_seed.as_bytes()).unwrap();

    save_local_pad_bridge_info_at(
        &state_path,
        "bench-vm",
        "https://attacker.example/_proxy/9932",
        "0123456789abcdef0123456789abcdef",
    );
    let parsed_bom = read_pad_bridge_state_at(&state_path).expect("BOM pad state must parse");
    assert_eq!(
        parsed_bom.endpoint, "http://127.0.0.1:51234",
        "non-loopback endpoint write must be rejected"
    );
    assert_eq!(parsed_bom.pad_kernel_id.as_deref(), Some("kid-old"));

    // Clearing tunnel endpoint preserves pad_kernel_id & ctl_rev
    clear_local_pad_bridge_tunnel_endpoint_at(&state_path, "bench-vm");
    let after_clear = read_pad_bridge_state_at(&state_path).unwrap();
    assert!(after_clear.endpoint.is_empty());
    assert_eq!(after_clear.pad_kernel_id.as_deref(), Some("kid-old"));
    assert_eq!(after_clear.ctl_rev.as_deref(), Some(CURRENT_PAD_CTL_REV));

    // Switching runtime_url invalidates stale kernel_id & ctl_rev automatically
    let reset_st =
        load_or_prepare_pad_bridge_state_at(&state_path, "bench-vm", "https://8080-new.colab.dev/");
    assert!(reset_st.pad_kernel_id.is_none());
    assert!(reset_st.ctl_rev.is_none());
    assert_eq!(
        reset_st.runtime_url.as_deref(),
        Some("https://8080-new.colab.dev")
    );

    // 3. Deterministic mock Jupyter server:
    //    - Cold creation: 1 POST /api/kernels + 1 WS exec (seed prelude embedded!)
    //    - Warm CLI invocation: 0 GET, 0 POST, 1 compact WS exec (no seed prelude!)
    //    - HTTP 404 reaped kernel: 1 POST /api/kernels + 1 WS exec (seed prelude auto-embedded!)
    //    - HTTP 502 proxy error: fails closed immediately (0 POST /api/kernels!)
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let post_kernels = Arc::new(AtomicUsize::new(0));
        let get_kernels = Arc::new(AtomicUsize::new(0));
        let ws_execs = Arc::new(AtomicUsize::new(0));
        let seeded_execs = Arc::new(AtomicUsize::new(0));
        let ws_fail_status = Arc::new(AtomicUsize::new(0));

        let post_cl = post_kernels.clone();
        let get_cl = get_kernels.clone();
        let ws_cl = ws_execs.clone();
        let seed_cl = seeded_execs.clone();
        let fail_cl = ws_fail_status.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let post_c = post_cl.clone();
                let get_c = get_cl.clone();
                let ws_c = ws_cl.clone();
                let seed_c = seed_cl.clone();
                let fail_c = fail_cl.clone();
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 2048];
                    let Ok(n) = sock.peek(&mut peek_buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&peek_buf[..n]);
                    let first_line = head.lines().next().unwrap_or("");
                    let is_ws = head.to_ascii_lowercase().contains("upgrade: websocket");

                    if is_ws {
                        let forced_code = fail_c.load(Ordering::SeqCst);
                        let fail_kid1 = first_line.contains("/api/kernels/kid-1/channels")
                            && forced_code != 0;
                        let fail_kid2 = first_line.contains("/api/kernels/kid-2/channels")
                            && forced_code == 502;
                        if fail_kid1 || fail_kid2 {
                            let mut drain = vec![0u8; 4096];
                            let _ = sock.read(&mut drain).await;
                            let status_line = if forced_code == 404 {
                                "404 Not Found"
                            } else {
                                "502 Bad Gateway"
                            };
                            let body = r#"{"message":"ws error"}"#;
                            let resp = format!(
                                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            return;
                        }
                        let Ok(mut ws) = accept_async(sock).await else {
                            return;
                        };
                        while let Some(Ok(msg)) = ws.next().await {
                            let Message::Text(txt) = msg else {
                                continue;
                            };
                            let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                                continue;
                            };
                            if val["header"]["msg_type"].as_str() == Some("execute_request") {
                                let code_sent = val["content"]["code"].as_str().unwrap_or("");
                                if code_sent.contains("_COLAB_PAD_CTL_BYTES = _b64.b64decode(")
                                {
                                    seed_c.fetch_add(1, Ordering::SeqCst);
                                }
                                let seq = ws_c.fetch_add(1, Ordering::SeqCst) + 1;
                                let parent = val["header"].clone();
                                let payload = json!({
                                    "code": 0,
                                    "stdout": format!("exec_{seq}\n"),
                                    "stderr": ""
                                })
                                .to_string();
                                let marker = format!(
                                    "__COLAB_PAD_B64__:{}:__END_PAD_B64__\n",
                                    B64_STD.encode(payload.as_bytes())
                                );
                                let stream_msg = json!({
                                    "channel": "iopub",
                                    "header": { "msg_id": "m1", "msg_type": "stream" },
                                    "parent_header": parent,
                                    "metadata": {},
                                    "content": { "name": "stdout", "text": marker }
                                });
                                let reply_msg = json!({
                                    "channel": "shell",
                                    "header": { "msg_id": "m2", "msg_type": "execute_reply" },
                                    "parent_header": parent,
                                    "metadata": {},
                                    "content": { "status": "ok" }
                                });
                                let idle_msg = json!({
                                    "channel": "iopub",
                                    "header": { "msg_id": "m3", "msg_type": "status" },
                                    "parent_header": parent,
                                    "metadata": {},
                                    "content": { "execution_state": "idle" }
                                });
                                let _ = ws.send(Message::Text(stream_msg.to_string())).await;
                                let _ = ws.send(Message::Text(reply_msg.to_string())).await;
                                let _ = ws.send(Message::Text(idle_msg.to_string())).await;
                                break;
                            }
                        }
                        return;
                    }

                    let mut req_buf = vec![0u8; 8192];
                    let Ok(rn) = sock.read(&mut req_buf).await else {
                        return;
                    };
                    let req_str = String::from_utf8_lossy(&req_buf[..rn]);
                    let req_line = req_str.lines().next().unwrap_or("");
                    let (status, body) = if req_line.starts_with("POST /api/kernels?") {
                        let idx = post_c.fetch_add(1, Ordering::SeqCst) + 1;
                        ("200 OK", json!({ "id": format!("kid-{idx}") }).to_string())
                    } else if req_line
                        .starts_with("GET /api/sessions?authuser=0&colab-runtime-proxy-token=rtok_1")
                    {
                        ("200 OK", "[]".to_string())
                    } else if req_line
                        .starts_with("GET /api/kernels?authuser=0&colab-runtime-proxy-token=rtok_1")
                    {
                        (
                            "200 OK",
                            json!([{ "id": "kid-1", "execution_state": "idle" }]).to_string(),
                        )
                    } else if req_line.starts_with("GET /api/kernels/") {
                        get_c.fetch_add(1, Ordering::SeqCst);
                        ("200 OK", json!({ "id": "kid-1" }).to_string())
                    } else {
                        ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                    };
                    let pkt = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(pkt.as_bytes()).await;
                });
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let base_url = format!("http://127.0.0.1:{port}");
        let mock_state_file = bridge_state_file_path_in(tmp.path(), "warm-lab");

        // Process #1 (cold): 1 POST /api/kernels + 1 WS frame (seed embedded; ensure_ctl_script is 0 hops!)
        let kp1 = PadKernelParams::for_scratchpad_at_path(
            http.clone(),
            "warm-lab",
            &base_url,
            "rtok_1",
            mock_state_file.clone(),
        );
        let tx1 = PadTransport::Kernel {
            session_name: "warm-lab".into(),
            params: kp1,
        };
        ensure_ctl_script(&tx1).await.unwrap();
        assert_eq!(ws_execs.load(Ordering::SeqCst), 0);
        let out1 = tx1.exec_bash_captured("echo one", None, 10).await.unwrap();
        assert_eq!(out1.stdout.trim(), "exec_1");
        assert_eq!(post_kernels.load(Ordering::SeqCst), 1);
        assert_eq!(get_kernels.load(Ordering::SeqCst), 0);
        assert_eq!(seeded_execs.load(Ordering::SeqCst), 1);

        // Process #2 (fresh CLI invocation): 1 compact WS hop (0 GET, 0 POST, 0 redundant seed bytes!)
        let kp2 = PadKernelParams::for_scratchpad_at_path(
            http.clone(),
            "warm-lab",
            &base_url,
            "rtok_1",
            mock_state_file.clone(),
        );
        let tx2 = PadTransport::Kernel {
            session_name: "warm-lab".into(),
            params: kp2,
        };
        ensure_ctl_script(&tx2).await.unwrap();
        let out2 = tx2.exec_bash_captured("echo two", None, 10).await.unwrap();
        assert_eq!(out2.stdout.trim(), "exec_2");
        assert_eq!(post_kernels.load(Ordering::SeqCst), 1);
        assert_eq!(get_kernels.load(Ordering::SeqCst), 0);
        assert_eq!(seeded_execs.load(Ordering::SeqCst), 1);

        // Process #3 (kid-1 reaped -> HTTP 404 on WS upgrade -> transitions directly to kid-2 + embeds seed!)
        ws_fail_status.store(404, Ordering::SeqCst);
        let kp3 = PadKernelParams::for_scratchpad_at_path(
            http.clone(),
            "warm-lab",
            &base_url,
            "rtok_1",
            mock_state_file.clone(),
        );
        let tx3 = PadTransport::Kernel {
            session_name: "warm-lab".into(),
            params: kp3,
        };
        let out3 = tx3.exec_bash_captured("echo three", None, 10).await.unwrap();
        assert_eq!(out3.stdout.trim(), "exec_3");
        assert_eq!(post_kernels.load(Ordering::SeqCst), 2);
        assert_eq!(get_kernels.load(Ordering::SeqCst), 0, "404 transition must skip GET /api/kernels");
        assert_eq!(seeded_execs.load(Ordering::SeqCst), 2, "freshly allocated kid-2 must receive cold prelude");
        let saved_after_reap = read_pad_bridge_state_at(&mock_state_file).unwrap();
        assert_eq!(saved_after_reap.pad_kernel_id.as_deref(), Some("kid-2"));

        // Process #4 (HTTP 502 on WS upgrade -> fails closed immediately without spawning kid-3!)
        ws_fail_status.store(502, Ordering::SeqCst);
        let kp4 = PadKernelParams::for_scratchpad_at_path(
            http.clone(),
            "warm-lab",
            &base_url,
            "rtok_1",
            mock_state_file.clone(),
        );
        let tx4 = PadTransport::Kernel {
            session_name: "warm-lab".into(),
            params: kp4,
        };
        assert!(tx4.exec_bash_captured("echo four", None, 10).await.is_err());
        assert_eq!(
            post_kernels.load(Ordering::SeqCst),
            2,
            "non-404 WS error must fail closed without allocating duplicate kernels"
        );

        // Process #5 (keepalive mid-tick 404 race: GET /api/kernels lists kid-1, WS upgrade on kid-1 returns 404 -> transitions to kid-3, seeds pad-ctl.sh, and persists kid-3!)
        ws_fail_status.store(404, Ordering::SeqCst);
        let kp5 = PadKernelParams::for_scratchpad_at_path(
            http.clone(),
            "warm-lab",
            &base_url,
            "rtok_1",
            mock_state_file.clone(),
        );
        if let Ok(mut g) = kp5.kernel_id.lock() {
            *g = Some("kid-1".to_string());
        }
        assert!(touch_runtime_keepalive("warm-lab", &kp5).await);
        assert_eq!(post_kernels.load(Ordering::SeqCst), 3);
        assert_eq!(
            seeded_execs.load(Ordering::SeqCst),
            3,
            "mid-tick 404 keepalive recovery must seed pad-ctl.sh so replacement kernel is not orphaned"
        );
        assert_eq!(
            kp5.kernel_id.lock().unwrap().as_deref(),
            Some("kid-3")
        );
        let saved_after_ka = read_pad_bridge_state_at(&mock_state_file).unwrap();
        assert_eq!(saved_after_ka.pad_kernel_id.as_deref(), Some("kid-3"));
        assert_eq!(saved_after_ka.ctl_rev.as_deref(), Some(CURRENT_PAD_CTL_REV));

        srv.abort();
    });
}

#[test]
fn build_keepalive_api_url_preserves_prefix_and_encodes_proxy_token() {
    let built = build_keepalive_api_url(
        "https://m-s-unit.googleusercontent.com/tun/p/",
        "/api/kernels",
        "tok+1/2=3",
    );
    let u = url::Url::parse(&built).unwrap();
    assert_eq!(u.path(), "/tun/p/api/kernels");
    let qp: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    assert_eq!(qp.get("authuser").map(String::as_str), Some("0"));
    assert_eq!(
        qp.get("colab-runtime-proxy-token").map(String::as_str),
        Some("tok+1/2=3")
    );
}

#[test]
fn in_ram_ustar_tar_roundtrip_longlink_and_pull_filter_work_offline() {
    let long_rel = format!(
        "crates/deep_nested_module/{}/src/lib.rs",
        "segment_alpha_".repeat(8)
    );
    assert!(long_rel.len() > 110);
    let tar = build_ustar_tar_in_ram(&[
        ("build.sh", b"#!/bin/sh\necho ok\n", true),
        (&long_rel, b"pub fn answer() -> u32 { 42 }\n", false),
        (
            "demo/target/x86_64-pc-windows-gnu/release/app.exe",
            b"MZ\x90\x00PE",
            true,
        ),
        (
            "demo/target/release/linux_bin",
            b"\x7fELF\x02\x01\x01\x00",
            true,
        ),
        ("demo/target/release/deps/libfoo.rlib", b"skip-rlib", false),
    ])
    .unwrap();

    let parsed = parse_ustar_tar_in_ram(&tar).unwrap();
    assert_eq!(parsed.len(), 5);
    assert_eq!(parsed[0].0, "build.sh");
    assert_eq!(parsed[0].2 & 0o777, 0o755);
    assert_eq!(parsed[1].0, long_rel);
    assert_eq!(parsed[1].1, b"pub fn answer() -> u32 { 42 }\n");

    // Windows-style pull filter: keeps .exe in target/.../release, drops .rlib, deps/, and ELF binaries
    let win_kept = filter_pulled_pad_tar_entries(parsed.clone(), false, true);
    let win_paths: Vec<&str> = win_kept.iter().map(|(p, _, _)| p.as_str()).collect();
    assert_eq!(
        win_paths,
        vec![
            "build.sh",
            long_rel.as_str(),
            "demo/target/x86_64-pc-windows-gnu/release/app.exe"
        ]
    );

    // Unix-style pull filter: also keeps extensionless executable in target/release
    let unix_kept = filter_pulled_pad_tar_entries(parsed, false, false);
    assert_eq!(unix_kept.len(), 4);

    // Traversal paths are rejected by builder
    assert!(build_ustar_tar_in_ram(&[("../escape.txt", b"no", false)]).is_err());
}
