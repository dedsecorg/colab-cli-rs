use super::*;
use crate::runtime::is_unauthorized_error;
use clap::error::ErrorKind;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[test]
fn api_selection_preserves_explicit_choice_and_settings_fallback() {
    use std::env::VarError;

    for choice in [true, false] {
        assert_eq!(
            resolve_use_public_api(Some(choice), || panic!("environment consulted")).unwrap(),
            Some(choice)
        );
    }
    assert_eq!(
        resolve_use_public_api(None, || Err(VarError::NotPresent)).unwrap(),
        None
    );
    assert_eq!(
        resolve_use_public_api(None, || Ok(" YES ".into())).unwrap(),
        Some(true)
    );
    assert_eq!(
        resolve_use_public_api(None, || Ok("off".into())).unwrap(),
        Some(false)
    );
    assert!(resolve_use_public_api(None, || Ok("invalid".into())).is_err());
}

#[test]
fn timeout_arguments_reject_bad_values() {
    for command in ["exec", "run"] {
        for value in ["-1", "NaN", "inf", "1e50"] {
            let mut args = vec!["colab", command, "--timeout", value];
            if command == "run" {
                args.push("script.py");
            }
            assert_eq!(
                Cli::try_parse_from(args).err().unwrap().kind(),
                ErrorKind::ValueValidation
            );
        }
    }
    assert!(matches!(
        Cli::try_parse_from(["colab", "exec", "--timeout=0"])
            .unwrap()
            .command,
        Some(Commands::Exec { timeout: 0.0, .. })
    ));
    assert!(matches!(
        Cli::try_parse_from(["colab", "run", "script.py"])
            .unwrap()
            .command,
        Some(Commands::Run { timeout: 30.0, .. })
    ));
}

#[test]
fn hardware_flags_conflict_on_all_commands() {
    for command in ["new", "start", "run", "ssh"] {
        let mut args = vec!["colab", command, "--gpu", "T4", "--tpu", "V5E1"];
        if command == "run" {
            args.push("script.py");
        }
        assert_eq!(
            Cli::try_parse_from(args).err().unwrap().kind(),
            ErrorKind::ArgumentConflict
        );
    }
}

#[test]
fn url_host_rejects_non_base_urls() {
    for invalid in [
        "not a URL",
        "https:/example.test",
        "file:///tmp",
        "https://u:p@example.test",
        "https://example.test/?query",
        "https://example.test/#fragment",
    ] {
        assert_eq!(
            Cli::try_parse_from(["colab", "url", "--host", invalid])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::ValueValidation
        );
    }
    assert_eq!(
        normalize_colab_host(" https://example.test:8443/prefix/ ").unwrap(),
        "https://example.test:8443/prefix"
    );
}

#[test]
fn history_export_rejects_unsupported_extensions() {
    let dir = tempfile::tempdir().unwrap();
    for invalid in ["file.csv", "no-extension"] {
        let output = dir.path().join(invalid);
        assert!(export_history(&[], "test", &output).is_err());
        assert!(!output.exists());
    }
    for ext in ["JSONL", "md", "txt", "ipynb"] {
        let output = dir.path().join(format!("history.{ext}"));
        export_history(&[], "test", &output).unwrap();
        assert!(output.is_file());
    }
}

#[test]
fn chat_cli_flags_parse_cleanly() {
    let parsed = Cli::try_parse_from([
        "colab",
        "chat",
        "-s",
        "llm-vm",
        "--port",
        "9931",
        "--remote-port",
        "8080",
        "--max-tokens",
        "-1",
        "--temperature",
        "0.15",
        "--preset-dir",
        ".colab/context",
        "--max-attach-bytes",
        "65536",
        "--resume",
        "--endpoint",
        "127.0.0.1:8080",
        "--think",
        "hide",
        "--web",
        "-p",
        "Review @src/main.rs",
    ])
    .expect("colab chat flags should parse");

    match parsed.command.expect("expected chat subcommand") {
        Commands::Chat {
            session,
            port,
            remote_port,
            max_tokens,
            temperature,
            preset_dir,
            no_preset,
            max_attach_bytes,
            resume,
            endpoint,
            think,
            web,
            prompt,
            ..
        } => {
            assert_eq!(session.as_deref(), Some("llm-vm"));
            assert_eq!(port, 9931);
            assert_eq!(remote_port, 8080);
            assert_eq!(max_tokens, -1);
            assert!((temperature - 0.15).abs() < f64::EPSILON);
            assert_eq!(preset_dir, Some(PathBuf::from(".colab/context")));
            assert!(!no_preset);
            assert_eq!(max_attach_bytes, 65536);
            assert_eq!(think.as_deref(), Some("hide"));
            assert_eq!(web.as_deref(), Some("on"));
            assert_eq!(resume.as_deref(), Some("latest"));
            assert_eq!(endpoint.as_deref(), Some("127.0.0.1:8080"));
            assert_eq!(prompt.as_deref(), Some("Review @src/main.rs"));
        }
        _ => panic!("expected Commands::Chat variant"),
    }
}

#[test]
fn pad_cli_subcommands_parse_cleanly() {
    let parsed = Cli::try_parse_from([
        "colab",
        "pad",
        "-s",
        "coder-lab",
        "run",
        "--win",
        "--pull",
        "cargo",
        "build",
        "--release",
    ])
    .expect("colab pad run flags should parse");

    match parsed.command.expect("expected pad subcommand") {
        Commands::Pad {
            session,
            action:
                Some(PadAction::Run {
                    windows_target,
                    auto_pull,
                    command,
                }),
            ..
        } => {
            assert_eq!(session.as_deref(), Some("coder-lab"));
            assert!(windows_target);
            assert!(auto_pull);
            assert_eq!(command, vec!["cargo", "build", "--release"]);
        }
        _ => panic!("expected Commands::Pad Run"),
    }

    assert!(Cli::try_parse_from(["colab", "pad", "use", "zig@latest", "rust@1.85.0"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "pad", "add", "crate:rayon", "npm:zod"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "chat", "--dev", "-p", "ping"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "dev", "--json", "status"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "dev", "status", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "dev", "status", "-s", "coder-lab", "--json"]).is_ok());
    assert!(Cli::try_parse_from([
        "colab",
        "dev",
        "-s",
        "coder-lab",
        "--json",
        "exec",
        "--win",
        "--pull",
        "cargo",
        "build",
        "--release"
    ])
    .is_ok());
    assert!(Cli::try_parse_from([
        "colab",
        "dev",
        "exec",
        "-s",
        "coder-lab",
        "--json",
        "--win",
        "--pull",
        "cargo",
        "build",
        "--release"
    ])
    .is_ok());
    assert!(
        Cli::try_parse_from(["colab", "dev", "--json", "win", "--root", "cargo", "check"]).is_ok()
    );
    assert!(
        Cli::try_parse_from(["colab", "dev", "win", "--json", "--root", "cargo", "check"]).is_ok()
    );
}

#[test]
fn bare_invocation_parses_to_none_while_invalid_args_error() {
    let bare = Cli::try_parse_from(["colab"]).expect("bare colab should parse cleanly");
    assert!(bare.command.is_none());

    assert_eq!(
        Cli::try_parse_from(["colab", "--definitely-invalid-flag"])
            .err()
            .unwrap()
            .kind(),
        ErrorKind::UnknownArgument
    );
    assert_eq!(
        Cli::try_parse_from(["colab", "definitely-invalid-subcommand"])
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidSubcommand
    );
}

#[test]
fn update_cli_subcommands_and_background_hook_rules_work() {
    let parsed =
        Cli::try_parse_from(["colab", "update", "--force", "--target", "v0.5.3", "--json"])
            .expect("colab update flags should parse");
    let parsed_cmd = parsed.command.expect("expected update subcommand");
    assert!(!should_run_background_update_hook(&parsed_cmd));
    match parsed_cmd {
        Commands::Update {
            check,
            force,
            target,
            winget,
            json,
            action,
        } => {
            assert!(!check);
            assert!(force);
            assert_eq!(target.as_deref(), Some("v0.5.3"));
            assert!(!winget);
            assert!(json);
            assert!(action.is_none());
        }
        _ => panic!("expected Commands::Update"),
    }

    let auto_on = Cli::try_parse_from(["colab", "update", "auto", "on"]).unwrap();
    match auto_on.command.expect("expected update subcommand") {
        Commands::Update {
            action:
                Some(UpdateAction::Auto {
                    mode: Some(UpdateToggleMode::On),
                    json: false,
                }),
            ..
        } => {}
        _ => panic!("expected Commands::Update Auto On"),
    }

    assert!(Cli::try_parse_from(["colab", "self-update", "--check"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "update", "--winget"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "update", "status", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "update", "auto", "off", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "update", "check", "toggle"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "update", "check"]).is_ok());

    // Background hook must skip protocol / JSON / update commands and allow interactive commands
    let ssh_proxy = Cli::try_parse_from(["colab", "ssh", "--proxy-mode", "-s", "vm"])
        .unwrap()
        .command
        .unwrap();
    assert!(!should_run_background_update_hook(&ssh_proxy));
    let ssh_cmd = Cli::try_parse_from(["colab", "ssh", "-s", "vm", "--", "uname", "-a"])
        .unwrap()
        .command
        .unwrap();
    assert!(!should_run_background_update_hook(&ssh_cmd));
    let ssh_repl = Cli::try_parse_from(["colab", "ssh", "-s", "vm"])
        .unwrap()
        .command
        .unwrap();
    assert!(should_run_background_update_hook(&ssh_repl));
    let dev_json = Cli::try_parse_from(["colab", "dev", "status", "--json"])
        .unwrap()
        .command
        .unwrap();
    assert!(!should_run_background_update_hook(&dev_json));
    let sessions = Cli::try_parse_from(["colab", "sessions"])
        .unwrap()
        .command
        .unwrap();
    assert!(should_run_background_update_hook(&sessions));
    let comp = Cli::try_parse_from(["colab", "completions", "powershell"])
        .unwrap()
        .command
        .unwrap();
    assert!(!should_run_background_update_hook(&comp));

    assert_eq!(
        join_remote_shell_argv(&["python3".into(), "-c".into(), "print('hello world')".into()]),
        "python3 -c 'print('\\''hello world'\\'')'"
    );
    let (ed_prog, ed_args) =
        split_editor_command("\"C:\\Program Files\\VS Code\\Code.exe\" --wait -n").unwrap();
    assert_eq!(ed_prog, "C:\\Program Files\\VS Code\\Code.exe");
    assert_eq!(ed_args, vec!["--wait", "-n"]);

    assert_eq!(
        plan_unauthorized_recovery(
            "https://m-s-1.googleusercontent.com",
            "tok-old",
            Some(("https://m-s-1.googleusercontent.com", "tok-rotated")),
        ),
        UnauthorizedRecoveryPlan::RetryWithRotatedCreds
    );
    assert_eq!(
        plan_unauthorized_recovery(
            "https://m-s-1.googleusercontent.com",
            "tok-same",
            Some(("https://m-s-1.googleusercontent.com", "tok-same")),
        ),
        UnauthorizedRecoveryPlan::KeepSessionUnpruned
    );
    assert_eq!(
        plan_unauthorized_recovery("https://m-s-1.googleusercontent.com", "tok-old", None),
        UnauthorizedRecoveryPlan::PruneDeadAssignment
    );
    assert!(is_unauthorized_error(&anyhow::anyhow!(
        "HTTP 401: Runtime proxy token expired or invalid"
    )));
    assert!(!is_unauthorized_error(&anyhow::anyhow!(
        "HTTP 404: Runtime session lost"
    )));
}

#[test]
fn multi_account_auth_secrets_attach_specs_and_silent_setup_parse_cleanly() {
    let _ = state::validate_user_alias("work").unwrap();
    assert!(Cli::try_parse_from([
        "colab",
        "-u",
        "work",
        "--proxy",
        "socks5h://127.0.0.1:1080",
        "new",
        "--gpu",
        "G4"
    ])
    .is_ok());
    assert!(Cli::try_parse_from(["colab", "auth", "login", "--alias", "work", "--prefer"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "auth", "list", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "auth", "switch", "work"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "auth", "prefer", "--clear"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "auth", "secret", "set", "HF_TOKEN", "--stdin"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "auth", "userdata", "list", "--json"]).is_ok());
    assert!(
        Cli::try_parse_from(["colab", "auth", "secrets", "get", "HF_TOKEN", "--reveal"]).is_ok()
    );
    assert!(Cli::try_parse_from(["colab", "attach", "gpu-g4-s-1234", "-s", "browser-g4"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "specs", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "usage", "--json"]).is_ok());
    assert!(
        Cli::try_parse_from(["colab", "drivemount", "--force-remount", "--timeout", "120"]).is_ok()
    );
    assert!(Cli::try_parse_from([
        "colab",
        "init-gcp-project-for-public-api",
        "--project",
        "my-colab-proj",
        "--dry-run"
    ])
    .is_ok());

    let auth_tok_cmd = Cli::try_parse_from(["colab", "auth", "token"])
        .unwrap()
        .command
        .unwrap();
    assert!(!should_run_background_update_hook(&auth_tok_cmd));

    let mut stored = BTreeMap::new();
    stored.insert("HF_TOKEN".to_string(), "hf_stored_123".to_string());
    stored.insert("SHARED_KEY".to_string(), "from_keyring".to_string());
    let cli_envs = vec![("SHARED_KEY".to_string(), "from_cli_override".to_string())];
    let setup = build_silent_runtime_setup_py("import os", &stored, &cli_envs);
    assert!(setup.contains("google.colab.userdata"));
    assert!(setup.contains("del _colab_cli_apply_secrets"));
    assert!(setup.contains("from_cli_override"));
    assert!(!setup.contains("from_keyring"));
}

#[test]
fn v060_top_level_secret_whoami_api_check_inline_exec_and_drivemount_plan_work() {
    Cli::command().debug_assert();
    assert!(Cli::try_parse_from(["colab", "exec", "-s", "dev", "-e", "print(42)"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "exec", "-s", "dev", "--code", "print(42)"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "exec", "-f", "a.py", "--code", "print(42)"]).is_err());
    assert!(Cli::try_parse_from(["colab", "secret", "set", "HF_TOKEN", "--stdin"]).is_ok());
    assert!(
        Cli::try_parse_from(["colab", "secrets", "get", "HF_TOKEN", "--global", "--reveal"])
            .is_ok()
    );
    assert!(Cli::try_parse_from(["colab", "userdata", "list", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "secret", "list", "--global", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "auth", "secret", "list", "--global", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "whoami", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["colab", "test-public-api", "--json"]).is_ok());

    for args in [
        &["colab", "whoami", "--json"][..],
        &["colab", "test-public-api", "--json"][..],
        &["colab", "secret", "list", "--json"][..],
        &["colab", "secret", "list", "--global", "--json"][..],
        &["colab", "auth", "secret", "list", "--global", "--json"][..],
        &["colab", "secret", "--json", "list"][..],
        &["colab", "secrets", "get", "HF_TOKEN", "--reveal"][..],
        &[
            "colab", "secrets", "get", "HF_TOKEN", "--global", "--reveal",
        ][..],
    ] {
        let cmd = Cli::try_parse_from(args).unwrap().command.unwrap();
        assert!(
            !should_run_background_update_hook(&cmd),
            "expected background update hook suppressed for {args:?}"
        );
    }

    let (code_default, ws_default) = build_drivemount_plan("/content/drive", false, 120.0);
    assert!(code_default.contains("timeout_ms=120000"));
    assert!(!code_default.contains("force_remount=True"));
    assert_eq!(ws_default, 600.0);

    let (code_long, ws_long) = build_drivemount_plan("/content/drive", true, 350.0);
    assert!(code_long.contains("force_remount=True, timeout_ms=350000"));
    assert_eq!(ws_long, 760.0);

    let (code_zero, ws_zero) = build_drivemount_plan("/content/drive", false, 0.0);
    assert!(code_zero.contains("timeout_ms=3600000"));
    assert_eq!(ws_zero, 0.0);

    let (code_tricky, _) = build_drivemount_plan(
        "/content/drive's_\"mount\"\x07\u{2028}p\u{2029}",
        false,
        120.0,
    );
    assert!(!code_tricky.contains("\\u{"));
    assert!(!code_tricky.contains('\u{2028}'));
    assert!(!code_tricky.contains('\u{2029}'));
    assert!(code_tricky.contains(r#""/content/drive's_\"mount\"\u0007\u2028p\u2029""#));
}

#[test]
fn v064_crm_project_discovery_and_service_usage_parsers_handle_edge_cases() {
    use crate::commands::admin::{
        is_valid_gcp_project_id, parse_active_gcp_projects_from_crm,
        parse_service_usage_operation_done, select_single_gcp_project_id,
    };
    use serde_json::json;

    assert!(is_valid_gcp_project_id("my-colab-proj-123"));
    assert!(is_valid_gcp_project_id("domain.com:proj-1"));
    assert!(!is_valid_gcp_project_id(""));
    assert!(!is_valid_gcp_project_id("bad/slash"));

    let crm_doc = json!({
        "projects": [
            { "projectId": "sys-99887766", "lifecycleState": "ACTIVE" },
            { "projectId": "colab-quota-prod", "lifecycleState": "ACTIVE" },
            { "projectId": "old-deleted-proj", "lifecycleState": "DELETE_REQUESTED" }
        ]
    });
    let active = parse_active_gcp_projects_from_crm(&crm_doc);
    assert_eq!(active, vec!["colab-quota-prod".to_string()]);
    assert_eq!(
        select_single_gcp_project_id(&active, "default").unwrap(),
        "colab-quota-prod"
    );

    let multi = vec!["proj-alpha".to_string(), "proj-beta".to_string()];
    let multi_err = select_single_gcp_project_id(&multi, "default")
        .unwrap_err()
        .to_string();
    assert!(multi_err.contains("proj-alpha, proj-beta"));
    assert!(multi_err.contains("--project <GCP_PROJECT_ID>"));

    let empty_err = select_single_gcp_project_id(&[], "default")
        .unwrap_err()
        .to_string();
    assert!(empty_err.contains("No active GCP project found"));

    assert!(parse_service_usage_operation_done(&json!({
        "name": "operations/noop.DONE_OPERATION",
        "done": true
    }))
    .unwrap());
    assert!(!parse_service_usage_operation_done(&json!({
        "name": "operations/acf.12345",
        "done": false
    }))
    .unwrap());
    let op_err = parse_service_usage_operation_done(&json!({
        "name": "operations/acf.99999",
        "done": true,
        "error": { "code": 7, "message": "Billing must be enabled" }
    }))
    .unwrap_err()
    .to_string();
    assert!(op_err.contains("Billing must be enabled"));
}

fn assert_python_block_indentation(label: &str, code: &str) {
    let non_empty: Vec<(usize, &str, usize)> = code
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| (i + 1, l, l.len() - l.trim_start_matches(' ').len()))
        .collect();
    assert!(
        !non_empty.is_empty(),
        "{label} produced empty Python snippet"
    );
    for &(line_no, line, indent) in &non_empty {
        assert!(
            !line.starts_with('\t'),
            "{label} line {line_no} uses tab indentation: {line:?}"
        );
        assert_eq!(
            indent % 4,
            0,
            "{label} line {line_no} has non-4-space indent ({indent}): {line:?}"
        );
    }
    for pair in non_empty.windows(2) {
        let (prev_no, prev_line, prev_indent) = pair[0];
        let (next_no, next_line, next_indent) = pair[1];
        if prev_line.trim_end().ends_with(':') {
            assert_eq!(
                next_indent,
                prev_indent + 4,
                "{label} line {next_no} expected indent {} after ':' on line {prev_no}, got {next_indent}: {next_line:?}",
                prev_indent + 4
            );
        }
    }
}

fn extract_py_json_loads_payload(label: &str, code: &str, call_prefix: &str) -> serde_json::Value {
    let line = code
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(call_prefix))
        .unwrap_or_else(|| panic!("{label}: missing `{call_prefix}` line"));
    let rest = line
        .strip_prefix(call_prefix)
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or_else(|| panic!("{label}: malformed `{call_prefix}...)` call: {line}"));
    let raw_json: String = serde_json::from_str(rest)
        .unwrap_or_else(|e| panic!("{label}: outer string literal failed JSON parse: {e}"));
    serde_json::from_str(&raw_json)
        .unwrap_or_else(|e| panic!("{label}: inner JSON payload failed parse: {e}"))
}

#[test]
fn v061_all_embedded_python_snippets_parse_ast_and_execute_secret_injection() {
    let expected_hf = "hf_tricky'\"\\slash\nline\u{2028}sep\u{2029}para";
    let mut stored = BTreeMap::new();
    stored.insert("HF_TOKEN".to_string(), expected_hf.to_string());
    stored.insert("SHARED_KEY".to_string(), "from_keyring".to_string());
    let cli_envs = vec![
        ("SHARED_KEY".to_string(), "from_cli_override".to_string()),
        ("ONE_OFF_ENV".to_string(), "ephemeral_1".to_string()),
    ];

    let exec_setup = build_silent_runtime_setup_py(EXEC_PREFLIGHT_PY, &stored, &cli_envs);
    let repl_setup = build_silent_runtime_setup_py(REPL_PREFLIGHT_PY, &stored, &[]);
    let run_base = build_run_base_setup_py(&[
        "train.py".to_string(),
        "--prompt=hello\u{2028}world".to_string(),
    ]);
    let run_setup = build_silent_runtime_setup_py(&run_base, &stored, &cli_envs);
    let install_py = build_install_packages_py(&[
        "-r".to_string(),
        "/content/requirements.txt".to_string(),
        "torch==2.5.1".to_string(),
    ]);
    let (drivemount_py, _) = build_drivemount_plan("/content/drive", true, 120.0);
    let env_prelude = build_env_prelude(&cli_envs);

    let snippets: &[(&str, &str)] = &[
        ("EXEC_PREFLIGHT_PY", EXEC_PREFLIGHT_PY),
        ("REPL_PREFLIGHT_PY", REPL_PREFLIGHT_PY),
        ("VM_AUTH_PY", VM_AUTH_PY),
        ("KILL_STALE_SSHD_PY", ssh::KILL_STALE_SSHD_PY),
        ("exec_setup", &exec_setup),
        ("repl_setup", &repl_setup),
        ("run_base", &run_base),
        ("run_setup", &run_setup),
        ("install_py", &install_py),
        ("drivemount_py", &drivemount_py),
        ("env_prelude", &env_prelude),
    ];

    for &(label, code) in snippets {
        assert_python_block_indentation(label, code);
        assert!(!code.contains('\r'), "{label} contains raw CR line endings");
    }

    // Verify no raw U+2028/U+2029 line terminators leak unescaped into generated Python literals.
    assert!(!exec_setup.contains('\u{2028}'));
    assert!(!exec_setup.contains('\u{2029}'));
    assert!(!run_setup.contains('\u{2028}'));
    assert!(!run_setup.contains('\u{2029}'));

    // Pure-Rust verification of serialized payloads and warm-kernel vault swap invariants.
    let run_argv = extract_py_json_loads_payload("run_base", &run_base, "sys.argv = json.loads(");
    assert_eq!(
        run_argv,
        serde_json::json!(["train.py", "--prompt=hello\u{2028}world"])
    );

    let install_pkgs =
        extract_py_json_loads_payload("install_py", &install_py, "packages = json.loads(");
    assert_eq!(
        install_pkgs,
        serde_json::json!(["-r", "/content/requirements.txt", "torch==2.5.1"])
    );

    let setup_pass1 = build_silent_runtime_setup_py("pass", &stored, &cli_envs);
    assert!(setup_pass1.contains("if not hasattr(_ud, '_colab_cli_orig_get'):"));
    assert!(setup_pass1.contains("_prev_get = _ud._colab_cli_orig_get"));
    assert!(setup_pass1.contains("_colab_cli_apply_secrets()\ndel _colab_cli_apply_secrets"));

    let vault1 = extract_py_json_loads_payload("setup_pass1", &setup_pass1, "_vault = json.loads(");
    assert_eq!(vault1["HF_TOKEN"], expected_hf);
    assert_eq!(vault1["SHARED_KEY"], "from_cli_override");
    assert_eq!(vault1["ONE_OFF_ENV"], "ephemeral_1");
    assert!(vault1.get("MISSING_SECRET").is_none());

    let mut stored_pass2 = BTreeMap::new();
    stored_pass2.insert("SECOND_PASS_ONLY".to_string(), "fresh_val".to_string());
    let setup_pass2 = build_silent_runtime_setup_py("pass", &stored_pass2, &[]);
    let vault2 = extract_py_json_loads_payload("setup_pass2", &setup_pass2, "_vault = json.loads(");
    assert_eq!(vault2["SECOND_PASS_ONLY"], "fresh_val");
    assert!(
        vault2.get("ONE_OFF_ENV").is_none(),
        "stale ONE_OFF_ENV should not remain in vault on pass 2"
    );
}
