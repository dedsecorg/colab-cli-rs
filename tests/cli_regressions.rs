use std::path::Path;
use std::process::{Command, Output};

fn colab(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_colab"));
    command
        .env("USERPROFILE", home)
        .env("HOME", home)
        .env_remove("COLAB_CLI_PUBLIC_API");
    command
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn explicit_api_flags_override_environment_but_conflict_with_each_other() {
    let home = tempfile::tempdir().unwrap();
    for (value, flag) in [
        ("true", "--no-public-api"),
        ("false", "--public-api"),
        ("invalid", "--no-public-api"),
    ] {
        assert_success(
            colab(home.path())
                .env("COLAB_CLI_PUBLIC_API", value)
                .args([flag, "version"])
                .output()
                .unwrap(),
        );
    }
    for args in [
        ["--public-api", "version", "--no-public-api"],
        ["--no-public-api", "version", "--public-api"],
    ] {
        let output = colab(home.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
    let invalid = colab(home.path())
        .env("COLAB_CLI_PUBLIC_API", "invalid")
        .arg("version")
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Invalid COLAB_CLI_PUBLIC_API"));
}

#[test]
fn history_exports_empty_saved_session_and_rejects_unknown_session() {
    let home = tempfile::tempdir().unwrap();
    let export = home.path().join("history.jsonl");
    let config = home.path().join("sessions.json");
    let name = format!("test-{}", uuid::Uuid::new_v4());
    std::fs::write(
        &config,
        serde_json::json!({
            (&name): {"name": &name, "token": "", "url": "", "endpoint": ""}
        })
        .to_string(),
    )
    .unwrap();
    let log = || {
        let mut command = colab(home.path());
        command
            .arg("--config")
            .arg(&config)
            .args(["log", "-o"])
            .arg(&export);
        command
    };
    assert_success(log().args(["-s", &name]).output().unwrap());
    assert_eq!(std::fs::read(&export).unwrap(), b"");
    std::fs::remove_file(&export).unwrap();
    let unknown = format!("{name}-unknown");
    let missing = log().args(["-s", &unknown]).output().unwrap();
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("No session or recorded history found")
    );
    assert!(!export.exists());
    assert_success(log().args(["--type", &unknown]).output().unwrap());
    assert_eq!(std::fs::read(&export).unwrap(), b"");
}

#[test]
fn cli_rejects_traversal_and_reserved_session_names_and_conflicting_update_flags() {
    let home = tempfile::tempdir().unwrap();
    for bad_session in ["../evil", "..\\evil", "CON", "NUL", "COM1"] {
        let out = colab(home.path())
            .args(["log", "-s", bad_session])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected session {bad_session:?} to fail"
        );
    }

    for bad_update in [
        &["update", "--winget", "--check"][..],
        &["update", "--check", "status"][..],
        &["update", "--target", "v0.5.5", "status"][..],
    ] {
        let out = colab(home.path()).args(bad_update).output().unwrap();
        assert!(
            !out.status.success(),
            "expected update args {bad_update:?} to fail"
        );
    }
}

#[test]
fn dev_win_json_propagates_real_exit_code() {
    let home = tempfile::tempdir().unwrap();
    let ok_out = colab(home.path())
        .args(["dev", "--json", "win", "Write-Output 'exit 7'"])
        .output()
        .unwrap();
    assert_success(ok_out);

    let fail_out = colab(home.path())
        .args(["dev", "--json", "win", "exit 7"])
        .output()
        .unwrap();
    assert_eq!(fail_out.status.code(), Some(7));
    let doc: serde_json::Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["exit_code"], 7);
}

#[test]
fn version_subcommand_and_flag_match_package_version() {
    let home = tempfile::tempdir().unwrap();
    let expected = env!("CARGO_PKG_VERSION");

    let sub_out = colab(home.path()).arg("version").output().unwrap();
    assert_success(sub_out.clone());
    assert_eq!(
        String::from_utf8_lossy(&sub_out.stdout).trim(),
        format!("Version: {expected}")
    );

    let flag_out = colab(home.path()).arg("--version").output().unwrap();
    assert_success(flag_out.clone());
    assert_eq!(
        String::from_utf8_lossy(&flag_out.stdout).trim(),
        format!("colab {expected}")
    );
}

#[test]
fn bare_invocation_prints_help_to_stdout_and_exits_zero_while_invalid_args_exit_two() {
    let home = tempfile::tempdir().unwrap();
    let bare_out = colab(home.path()).output().unwrap();
    assert_eq!(
        bare_out.status.code(),
        Some(0),
        "bare colab invocation must exit 0 for WinGet validation; stderr: {}",
        String::from_utf8_lossy(&bare_out.stderr)
    );
    assert!(
        bare_out.stderr.is_empty(),
        "bare colab invocation should write help to stdout, not stderr: {}",
        String::from_utf8_lossy(&bare_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&bare_out.stdout);
    assert!(
        stdout.contains("Usage: colab")
            && stdout.contains("Commands:")
            && stdout.contains("Options:")
            && stdout.contains("whoami")
            && stdout.contains("test-public-api")
            && stdout.contains("secret"),
        "unexpected bare stdout: {stdout}"
    );

    for bad_args in [&["--unknown-flag-xyz"][..], &["unknown-subcommand-xyz"][..]] {
        let bad_out = colab(home.path()).args(bad_args).output().unwrap();
        assert_eq!(
            bad_out.status.code(),
            Some(2),
            "invalid args {bad_args:?} should still exit 2"
        );
        assert!(!bad_out.stderr.is_empty());
    }
}

#[test]
fn chat_one_shot_streams_sse_expands_at_file_and_keeps_win_exec_off_by_default() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("note.txt"), "magic_payload_42").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_chat_body = Arc::new(Mutex::new(String::new()));
    let captured_clone = Arc::clone(&captured_chat_body);

    let srv = std::thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .ok();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                                for line in hdr_str.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(he) = header_end {
                            if buf.len() >= he + content_len {
                                break;
                            }
                        }
                    }
                }
            }
            let req_text = String::from_utf8_lossy(&buf);
            let path = req_text
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");

            if path.starts_with("/v1/chat/completions") {
                if let Some(he) = header_end {
                    *captured_clone.lock().unwrap() =
                        String::from_utf8_lossy(&buf[he..]).into_owned();
                }
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Streamed \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"reply ok\"}}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                break;
            } else if path.starts_with("/props") {
                let body = r#"{"default_generation_settings":{"n_ctx":32768}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let body = r#"{"status":"ok"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let out = colab(home.path())
        .current_dir(workspace.path())
        .env_remove("COLAB_WIN_EXEC")
        .args([
            "chat",
            "--endpoint",
            &addr.to_string(),
            "--no-preset",
            "--web",
            "off",
            "-p",
            "Check @note.txt",
        ])
        .output()
        .unwrap();
    assert_success(out.clone());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Streamed reply ok"),
        "unexpected chat stdout: {stdout}"
    );

    srv.join().unwrap();
    let body = captured_chat_body.lock().unwrap().clone();
    assert!(
        body.contains("magic_payload_42"),
        "expected @note.txt payload in wire request: {body}"
    );
    assert!(
        !body.contains("win_exec"),
        "win_exec must not be exposed by default: {body}"
    );
}
