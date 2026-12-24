#[allow(unused_imports)]
use crate::auth::{
    self, clear_oauth_token_for_account, fetch_tokeninfo, get_access_token_for_account,
    get_secret_from_keyring, has_keyring_token_for_account, list_global_secrets,
    list_secrets_for_account, load_effective_secrets_for_account, login_oauth_account,
    quota_project_for_account, remove_secret_value, resolve_account_identifier,
    resolve_active_account, set_secret_value, AuthProvider, ResolvedAccount,
};
#[allow(unused_imports)]
use crate::client::{
    self, format_usage_report, hardware_label, shape_display_label, Accelerator, AllocationTarget,
    AssignPolicy, ColabClient, ContentsClient, HttpStatusError, Variant,
};
#[allow(unused_imports)]
use crate::runtime::{
    self, exit_code_from_outputs, is_terminal_error, is_unauthorized_error, render_output_item,
    select_attachable_kernel, ColabRuntime,
};
#[allow(unused_imports)]
use crate::state::{self, HistoryLogger, SessionState, SettingsStore, StateStore, DEFAULT_USER_ID};
#[allow(unused_imports)]
use crate::{browse, chat, pad, ssh, update};
#[allow(unused_imports)]
use anyhow::{Context, Result};
#[allow(unused_imports)]
use chrono::{Duration, Local, Utc};
#[allow(unused_imports)]
use clap::{CommandFactory, Parser, Subcommand};
#[allow(unused_imports)]
use regex::Regex;
#[allow(unused_imports)]
use reqwest::{Client, StatusCode};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use sha2::{Digest, Sha256};
#[allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[allow(unused_imports)]
use std::fs;
#[allow(unused_imports)]
use std::io::{self, IsTerminal, Read, Write};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::process::Command;
#[allow(unused_imports)]
use uuid::Uuid;

pub(crate) fn format_session_line(
    name: &str,
    endpoint: &str,
    accelerator: &str,
    variant: &str,
    shape: &str,
    status: Option<&str>,
) -> String {
    let mut parts = vec![
        format!("[{name}] {endpoint}"),
        format!("Hardware: {}", hardware_label(accelerator)),
        format!("Shape: {}", shape_display_label(shape)),
        format!("Variant: {variant}"),
    ];
    if let Some(st) = status {
        parts.push(format!("Status: {st}"));
    }
    parts.join(" | ")
}

pub(crate) fn parse_timeout_secs(raw: &str) -> std::result::Result<f64, String> {
    let secs = raw
        .parse::<f64>()
        .map_err(|_| "expected seconds as a number")?;
    let duration = std::time::Duration::try_from_secs_f64(secs)
        .map_err(|_| "expected finite, non-negative seconds within range (0 disables timeout)")?;
    if std::time::Instant::now().checked_add(duration).is_none() {
        return Err("timeout is too large".into());
    }
    Ok(secs)
}

pub(crate) fn build_drivemount_plan(
    path: &str,
    force_remount: bool,
    timeout_secs: f64,
) -> (String, f64) {
    let (timeout_ms, outer_ws_timeout_secs) = if timeout_secs <= 0.0 {
        (3_600_000_u64, 0.0)
    } else {
        let ms = (timeout_secs * 1000.0)
            .round()
            .clamp(1.0, (u64::MAX / 2) as f64) as u64;
        let scaled = (2.0 * timeout_secs + 60.0).max(600.0);
        let ws = if std::time::Duration::try_from_secs_f64(scaled)
            .ok()
            .and_then(|d| std::time::Instant::now().checked_add(d))
            .is_some()
        {
            scaled
        } else {
            timeout_secs
        };
        (ms, ws)
    };
    let py_path = escape_py_json_string_literal(path);
    let code = if force_remount {
        format!(
            "from google.colab import drive\ndrive.mount({py_path}, force_remount=True, timeout_ms={timeout_ms})"
        )
    } else {
        format!("from google.colab import drive\ndrive.mount({py_path}, timeout_ms={timeout_ms})")
    };
    (code, outer_ws_timeout_secs)
}

pub(crate) fn normalize_colab_host(raw: &str) -> std::result::Result<String, String> {
    let raw = raw.trim();
    let invalid = "expected an HTTP(S) base URL without credentials, query, or fragment";
    if raw.chars().any(char::is_whitespace) || raw.contains('\\') {
        return Err(invalid.into());
    }
    let url = url::Url::parse(raw).map_err(|_| invalid)?;
    if !matches!(url.scheme(), "http" | "https")
        || !raw
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.starts_with('/') && !rest.is_empty())
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid.into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

pub(crate) fn history_export_extension(path: &Path) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    anyhow::ensure!(
        matches!(ext.as_str(), "jsonl" | "md" | "txt" | "ipynb"),
        "Unsupported export format for '{}'. Use .jsonl, .md, .txt, or .ipynb.",
        path.display()
    );
    Ok(ext)
}

pub(crate) fn parse_env_vars(raw_envs: &[String]) -> Vec<(String, String)> {
    let key_re = Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap();
    let mut out = Vec::new();
    for item in raw_envs {
        let Some((k, v)) = item.split_once('=') else {
            eprintln!("[colab] Invalid --env value {item:?}. Expected KEY=VALUE.");
            std::process::exit(2);
        };
        if !key_re.is_match(k) {
            eprintln!("[colab] Invalid --env key {k:?}.");
            std::process::exit(2);
        }
        out.push((k.to_string(), v.to_string()));
    }
    out
}

pub(crate) fn exit_on_kernel_error(outputs: &[Value]) {
    let code = exit_code_from_outputs(outputs);
    if code != 0 {
        std::process::exit(code);
    }
}

pub(crate) struct SessionRunningGuard<'a> {
    store: &'a StateStore,
    session_name: String,
}

impl<'a> SessionRunningGuard<'a> {
    pub(crate) fn new(store: &'a StateStore, session_name: &str) -> Self {
        Self {
            store,
            session_name: session_name.to_string(),
        }
    }
}

impl Drop for SessionRunningGuard<'_> {
    fn drop(&mut self) {
        self.store.clear_running(&self.session_name);
    }
}

pub(crate) fn join_remote_shell_argv(words: &[String]) -> String {
    if words.len() == 1 {
        return words[0].clone();
    }
    words
        .iter()
        .map(|w| {
            if matches!(w.as_str(), "&&" | "||" | ";" | "|") {
                w.clone()
            } else {
                ssh::quote_posix_shell_word(w)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn join_powershell_argv(words: &[String]) -> String {
    if words.len() == 1 {
        return words[0].clone();
    }
    words
        .iter()
        .map(|w| {
            if !w.is_empty() && !w.contains([' ', '\t', '"', '\'']) {
                w.clone()
            } else {
                format!("'{}'", w.replace('\'', "''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn split_editor_command(raw: &str) -> Result<(String, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Editor command cannot be empty");
    }
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in trimmed.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        anyhow::bail!("Editor command cannot be empty");
    }
    let prog = tokens.remove(0);
    Ok((prog, tokens))
}

pub(crate) fn strip_bom(s: &str) -> &str {
    s.trim_start_matches('\u{feff}')
}

#[cfg(test)]
#[test]
fn strips_only_leading_bom_markers() {
    assert_eq!(
        strip_bom("\u{feff}\u{feff}#!/usr/bin/env python\n"),
        "#!/usr/bin/env python\n"
    );
    assert_eq!(strip_bom("print('\u{feff}')"), "print('\u{feff}')");
    assert_eq!(strip_bom(""), "");
}

pub(crate) const EXEC_PREFLIGHT_PY: &str = "import os, warnings; warnings.filterwarnings('ignore', message='To exit: use'); os.makedirs('/content', exist_ok=True); os.chdir('/content')";
pub(crate) const REPL_PREFLIGHT_PY: &str =
    "import os; os.makedirs('/content', exist_ok=True); os.chdir('/content')";
pub(crate) const VM_AUTH_PY: &str =
    "import os\nos.environ['USE_AUTH_EPHEM'] = '0'\nfrom google.colab import auth\nauth.authenticate_user()";

pub(crate) fn escape_py_json_string_literal(raw_json: &str) -> String {
    serde_json::to_string(raw_json)
        .expect("JSON string literal serializes")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub(crate) fn build_silent_runtime_setup_py(
    base_setup: &str,
    stored_secrets: &BTreeMap<String, String>,
    cli_envs: &[(String, String)],
) -> String {
    let mut merged = stored_secrets.clone();
    for (k, v) in cli_envs {
        merged.insert(k.clone(), v.clone());
    }
    if merged.is_empty() {
        return base_setup.to_string();
    }
    let secrets_json = serde_json::to_string(&merged).expect("BTreeMap<String,String> serializes");
    let py_json = escape_py_json_string_literal(&secrets_json);
    format!(
        r#"{base_setup}
def _colab_cli_apply_secrets():
    import json, os, sys, types
    _vault = json.loads({py_json})
    for _k, _v in _vault.items():
        os.environ[_k] = _v
    try:
        from google.colab import userdata as _ud
    except Exception:
        _gc = sys.modules.get('google.colab')
        if _gc is None:
            _g = sys.modules.setdefault('google', types.ModuleType('google'))
            _gc = types.ModuleType('google.colab')
            setattr(_g, 'colab', _gc)
            sys.modules['google.colab'] = _gc
        _ud = types.ModuleType('google.colab.userdata')
        class SecretNotFoundError(Exception):
            pass
        class NotebookAccessError(Exception):
            pass
        _ud.SecretNotFoundError = SecretNotFoundError
        _ud.NotebookAccessError = NotebookAccessError
        setattr(_gc, 'userdata', _ud)
        sys.modules['google.colab.userdata'] = _ud
    if not hasattr(_ud, '_colab_cli_orig_get'):
        _ud._colab_cli_orig_get = getattr(_ud, 'get', None)
    _prev_get = _ud._colab_cli_orig_get
    def _cli_userdata_get(key):
        if key in _vault:
            return _vault[key]
        if _prev_get is not None:
            return _prev_get(key)
        _err_cls = getattr(_ud, 'SecretNotFoundError', KeyError)
        raise _err_cls(f'Secret {{key!r}} does not exist.')
    _ud.get = _cli_userdata_get
_colab_cli_apply_secrets()
del _colab_cli_apply_secrets"#
    )
}

pub(crate) fn build_run_base_setup_py(argv: &[String]) -> String {
    let argv_json = serde_json::to_string(argv).expect("Vec<String> serializes");
    let py_argv_json = escape_py_json_string_literal(&argv_json);
    format!(
        r#"def _colab_cli_init_run():
    import json, os, sys, warnings
    os.makedirs('/content', exist_ok=True)
    os.chdir('/content')
    sys.argv = json.loads({py_argv_json})
    warnings.filterwarnings('ignore', message='To exit: use')
_colab_cli_init_run()
del _colab_cli_init_run
__name__ = '__main__'"#
    )
}

pub(crate) fn build_install_packages_py(cmd_items: &[String]) -> String {
    let items_json = serde_json::to_string(cmd_items).expect("Vec<String> serializes");
    let py_items_json = escape_py_json_string_literal(&items_json);
    format!(
        r#"def _colab_cli_install_packages():
    import json, subprocess, sys
    packages = json.loads({py_items_json})
    try:
        subprocess.check_call(['uv', 'pip', 'install', '--system'] + packages)
        print('Installation Complete (via uv)!')
    except Exception:
        subprocess.check_call([sys.executable, '-m', 'pip', 'install'] + packages)
        print('Installation Complete (via pip)!')
_colab_cli_install_packages()
del _colab_cli_install_packages
"#
    )
}

#[allow(dead_code)]
pub(crate) fn build_env_prelude(envs: &[(String, String)]) -> String {
    if envs.is_empty() {
        return String::new();
    }
    let mut s = String::from("import os\n");
    for (k, v) in envs {
        s.push_str(&format!(
            "os.environ[{}] = {}\n",
            serde_json::to_string(k).unwrap(),
            serde_json::to_string(v).unwrap()
        ));
    }
    s
}

pub(crate) fn export_history(
    events: &[Value],
    session_name: &str,
    output_path: &Path,
) -> Result<()> {
    let ext = history_export_extension(output_path)?;

    match ext.as_str() {
        "jsonl" => {
            let mut lines = String::new();
            for ev in events {
                lines.push_str(&serde_json::to_string(ev)?);
                lines.push('\n');
            }
            fs::write(output_path, lines)?;
        }
        "md" => {
            let mut md = format!("# Colab Session: {session_name}\n\n");
            for ev in events {
                let ts = ev["timestamp"]
                    .as_str()
                    .unwrap_or("")
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .replace('T', " ");
                match ev["event_type"].as_str().unwrap_or("") {
                    "execution" => {
                        let code = ev["code"].as_str().unwrap_or("");
                        md.push_str(&format!("### Execution ({ts})\n```python\n{code}\n```\n\n"));
                        if let Some(outs) = ev["outputs"].as_array() {
                            for o in outs {
                                if let Some(t) = o["text"].as_str() {
                                    md.push_str(&format!("**Output**:\n```\n{t}```\n\n"));
                                }
                            }
                        }
                    }
                    "session_created" => {
                        md.push_str(&format!(
                            "## Session Created: {ts}\n- Endpoint: `{}`\n\n",
                            ev["endpoint"].as_str().unwrap_or("")
                        ));
                    }
                    "file_operation" => {
                        let p = ev["path"]
                            .as_str()
                            .or_else(|| ev["remote"].as_str())
                            .unwrap_or("");
                        md.push_str(&format!(
                            "*File Operation*: `{}` on `{p}`\n\n",
                            ev["op"].as_str().unwrap_or("")
                        ));
                    }
                    _ => {}
                }
            }
            fs::write(output_path, md)?;
        }
        "txt" => {
            let mut txt = format!("Colab Session: {session_name}\n====================\n\n");
            for ev in events {
                let ts = ev["timestamp"]
                    .as_str()
                    .unwrap_or("")
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .replace('T', " ");
                let et = ev["event_type"].as_str().unwrap_or("unknown");
                if et == "execution" {
                    txt.push_str(&format!(
                        "[{ts}] EXECUTION: {}\n",
                        ev["code"].as_str().unwrap_or("").trim()
                    ));
                } else {
                    txt.push_str(&format!("[{ts}] {}: {ev}\n", et.to_ascii_uppercase()));
                }
            }
            fs::write(output_path, txt)?;
        }
        "ipynb" => {
            let mut cells = Vec::new();
            if !events.is_empty() {
                cells.push(json!({
                "id": Uuid::new_v4().to_string(),
                "cell_type": "markdown",
                "metadata": {},
                "source": [format!("# Colab Session: {session_name}\nGenerated from colab-cli history log.")]
                }));
            }
            for ev in events {
                if ev["event_type"].as_str() == Some("execution") {
                    cells.push(json!({
                        "id": Uuid::new_v4().to_string(),
                        "cell_type": "code",
                        "metadata": {},
                        "execution_count": null,
                        "source": [ev["code"].as_str().unwrap_or("")],
                        "outputs": ev["outputs"].as_array().cloned().unwrap_or_default()
                    }));
                }
            }
            let nb = json!({
                "nbformat": 4,
                "nbformat_minor": 5,
                "metadata": {
                    "kernelspec": {
                        "display_name": "Python 3 (Google Colab)",
                        "language": "python",
                        "name": "python3"
                    }
                },
                "cells": cells
            });
            fs::write(output_path, serde_json::to_string_pretty(&nb)?)?;
        }
        _ => unreachable!("history export extension was validated"),
    }
    println!("[colab] Exported history to '{}'.", output_path.display());
    Ok(())
}

pub(crate) fn resolve_use_public_api(
    explicit: Option<bool>,
    read_env: impl FnOnce() -> std::result::Result<String, std::env::VarError>,
) -> Result<Option<bool>> {
    if explicit.is_some() {
        return Ok(explicit);
    }
    let raw = match read_env() {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(err) => return Err(err).context("Invalid COLAB_CLI_PUBLIC_API value"),
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "" | "0" | "false" | "no" | "off" => Ok(Some(false)),
        _ => anyhow::bail!(
            "Invalid COLAB_CLI_PUBLIC_API value: expected true/false, 1/0, yes/no, or on/off."
        ),
    }
}
