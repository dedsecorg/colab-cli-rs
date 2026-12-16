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
