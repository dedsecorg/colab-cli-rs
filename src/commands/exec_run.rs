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

use crate::cli::*;
use crate::context::*;
use crate::helpers::*;

pub(crate) async fn run(ctx: &AppContext, command: Commands) -> Result<()> {
    match command {
        Commands::Exec {
            session,
            file,
            code,
            output_image,
            timeout,
            env,
        } => {
            let envs = parse_env_vars(&env);
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let stored_secrets = load_effective_secrets_for_account(
                &ctx.settings_store.load(),
                s.effective_account(),
            );
            let injected_keys: Vec<String> = {
                let mut set: BTreeSet<String> = stored_secrets.keys().cloned().collect();
                for (k, _) in &envs {
                    set.insert(k.clone());
                }
                set.into_iter().collect()
            };

            let mut notebook_json: Option<Value> = None;
            // (cell_index_in_nb, code_str, optional_id)
            let mut blocks: Vec<(Option<usize>, String, Option<String>)> = Vec::new();

            if let Some(inline_code) = code {
                blocks.push((None, strip_bom(&inline_code).to_owned(), None));
            } else if let Some(ref fpath) = file {
                let is_nb = fpath.extension().and_then(|e| e.to_str()) == Some("ipynb");
                if is_nb {
                    println!("[colab] Parsing notebook '{}'...", fpath.display());
                    let raw = fs::read_to_string(fpath)?;
                    let mut nb: Value = serde_json::from_str(strip_bom(&raw))?;
                    if let Some(cells) = nb["cells"].as_array_mut() {
                        for (idx, cell) in cells.iter_mut().enumerate() {
                            if cell.get("id").and_then(|v| v.as_str()).is_none() {
                                cell["id"] = Value::String(Uuid::new_v4().to_string());
                            }
                            if cell["cell_type"].as_str() == Some("code") {
                                let src = match &cell["source"] {
                                    Value::String(st) => st.clone(),
                                    Value::Array(arr) => {
                                        arr.iter().filter_map(|v| v.as_str()).collect()
                                    }
                                    _ => String::new(),
                                };
                                let cid = cell["id"].as_str().map(String::from);
                                blocks.push((Some(idx), src, cid));
                            }
                        }
                    }
                    notebook_json = Some(nb);
                } else {
                    let raw = fs::read_to_string(fpath)?;
                    blocks.push((None, strip_bom(&raw).to_owned(), None));
                }
            } else {
                if io::stdin().is_terminal() {
                    eprintln!(
                        "[colab] Error: No input provided. Pass -e/--code <code>, -f <file>, or pipe code."
                    );
                    std::process::exit(1);
                }
                let mut stdin_buf = String::new();
                io::stdin().read_to_string(&mut stdin_buf)?;
                blocks.push((None, strip_bom(&stdin_buf).to_owned(), None));
            }

            if !blocks.iter().any(|(_, c, _)| !c.trim().is_empty()) {
                return Ok(());
            }

            let mut rt = ColabRuntime::new(
                ctx.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );

            let exec_setup_py =
                build_silent_runtime_setup_py(EXEC_PREFLIGHT_PY, &stored_secrets, &envs);

            let label = file
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "stdin".to_string());
            let running_tag = format!("exec({label})");
            ctx.store.update_session(&name, |entry| {
                entry.running = Some(running_tag);
            })?;
            let _running_guard = SessionRunningGuard::new(&ctx.store, &name);

            let title_re = Regex::new(r"(?m)^\s*#\s*@title\s+(.*)").unwrap();
            let mut final_exit = 0;

            for (step_idx, (nb_cell_idx, raw_code, cid)) in blocks.iter().enumerate() {
                let full_code = raw_code.clone();
                let mut identifier = None;
                if notebook_json.is_some() {
                    identifier = title_re
                        .captures(&full_code)
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str().trim().to_string())
                        .or_else(|| cid.clone());
                    let id_str = identifier
                        .as_deref()
                        .filter(|x| !x.is_empty())
                        .map(|x| format!(" - {x}"))
                        .unwrap_or_default();
                    println!(
                        "[colab] Executing cell {}/{}{}...",
                        step_idx + 1,
                        blocks.len(),
                        id_str
                    );
                }

                let last_exec = (
                    label.clone(),
                    identifier,
                    Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                );
                ctx.store.update_session(&name, |entry| {
                    entry.last_execution = Some(last_exec);
                })?;

                let img_ref = output_image.as_deref();
                let setup_py = (step_idx == 0).then_some(exec_setup_py.as_str());
                let mut cell_res = {
                    let mut hook = |out: &Value| render_output_item(out, img_ref, true);
                    tokio::select! {
                        res = rt.execute_code_with_setup(setup_py, None, &full_code, false, Some(timeout), Some(&mut hook), None) => res,
                        _ = tokio::signal::ctrl_c() => {
                            Err(anyhow::anyhow!("Execution interrupted by Ctrl+C"))
                        }
                    }
                };
                if step_idx == 0 {
                    if let Err(ref e) = cell_res {
                        match ctx.recover_401_or_prune_terminal(&s, e).await {
                            Ok(Some(fresh)) => {
                                rt = ColabRuntime::new(
                                    ctx.http.clone(),
                                    &fresh.url,
                                    &fresh.token,
                                    fresh.kernel_id.clone(),
                                    fresh.session_id.clone(),
                                );
                                let mut hook = |out: &Value| render_output_item(out, img_ref, true);
                                cell_res = tokio::select! {
                                    res = rt.execute_code_with_setup(setup_py, None, &full_code, false, Some(timeout), Some(&mut hook), None) => res,
                                    _ = tokio::signal::ctrl_c() => {
                                        Err(anyhow::anyhow!("Execution interrupted by Ctrl+C"))
                                    }
                                };
                                if let Err(ref e2) = cell_res {
                                    if is_terminal_error(e2) {
                                        eprintln!(
                                            "[colab] Session '{name}' appears to be lost (404/401). Cleaning up."
                                        );
                                        ctx.prune_session(&name);
                                        std::process::exit(1);
                                    }
                                }
                            }
                            Ok(None) => {
                                eprintln!(
                                    "[colab] Session '{name}' appears to be lost (404/401). Cleaning up."
                                );
                                std::process::exit(1);
                            }
                            Err(()) => {}
                        }
                    }
                }
                let _ = ctx.sync_runtime_kernel_state(&name, &rt);
                let outputs = cell_res?;

                if let (Some(nb), Some(cidx)) = (notebook_json.as_mut(), nb_cell_idx) {
                    nb["cells"][*cidx]["outputs"] = Value::Array(outputs.clone());
                }

                let mut exec_ev = json!({
                    "code": full_code,
                    "outputs": outputs,
                    "cell_index": if blocks.len() > 1 { Some(step_idx) } else { None },
                    "cell_id": cid,
                });
                if !injected_keys.is_empty() {
                    exec_ev["injected_keys"] = json!(injected_keys);
                }
                ctx.history.log_event(&name, "execution", exec_ev);

                let ec = exit_code_from_outputs(&outputs);
                if ec != 0 {
                    final_exit = ec;
                    break;
                }
            }

            let end_kid = rt.kernel_id.clone();
            let end_sid = Some(rt.session_id.clone());
            ctx.store.update_session(&name, |entry| {
                entry.running = None;
                entry.kernel_id = end_kid;
                entry.session_id = end_sid;
            })?;
            drop(_running_guard);

            if let (Some(nb), Some(fpath)) = (notebook_json, file.as_ref()) {
                let stem = fpath.file_stem().unwrap_or_default().to_string_lossy();
                let out_nb = fpath.with_file_name(format!("{stem}_output.ipynb"));
                println!(
                    "[colab] Saving notebook with outputs to '{}'...",
                    out_nb.display()
                );
                fs::write(out_nb, serde_json::to_string_pretty(&nb)?)?;
            }

            if final_exit != 0 {
                std::process::exit(final_exit);
            }
        }

        Commands::Repl {
            session,
            output_image,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let mut rt = ColabRuntime::new(
                ctx.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );

            let stored_secrets = load_effective_secrets_for_account(
                &ctx.settings_store.load(),
                s.effective_account(),
            );
            let repl_setup_py =
                build_silent_runtime_setup_py(REPL_PREFLIGHT_PY, &stored_secrets, &[]);

            if !io::stdin().is_terminal() {
                let mut piped = String::new();
                io::stdin().read_to_string(&mut piped)?;
                if piped.trim().is_empty() {
                    return Ok(());
                }
                let img_ref = output_image.as_deref();
                let mut piped_res = {
                    let mut hook = |out: &Value| render_output_item(out, img_ref, false);
                    rt.execute_code_with_setup(
                        Some(repl_setup_py.as_str()),
                        None,
                        &piped,
                        false,
                        None,
                        Some(&mut hook),
                        None,
                    )
                    .await
                };
                if let Err(ref e) = piped_res {
                    match ctx.recover_401_or_prune_terminal(&s, e).await {
                        Ok(Some(fresh)) => {
                            rt = ColabRuntime::new(
                                ctx.http.clone(),
                                &fresh.url,
                                &fresh.token,
                                fresh.kernel_id.clone(),
                                fresh.session_id.clone(),
                            );
                            let mut hook = |out: &Value| render_output_item(out, img_ref, false);
                            piped_res = rt
                                .execute_code_with_setup(
                                    Some(repl_setup_py.as_str()),
                                    None,
                                    &piped,
                                    false,
                                    None,
                                    Some(&mut hook),
                                    None,
                                )
                                .await;
                            if let Err(ref e2) = piped_res {
                                if is_terminal_error(e2) {
                                    eprintln!(
                                        "[colab] Session '{name}' appears to be lost (404/401). Cleaning up."
                                    );
                                    ctx.prune_session(&name);
                                    std::process::exit(1);
                                }
                            }
                        }
                        Ok(None) => {
                            eprintln!(
                                "[colab] Session '{name}' appears to be lost (404/401). Cleaning up."
                            );
                            std::process::exit(1);
                        }
                        Err(()) => {}
                    }
                }
                ctx.sync_runtime_kernel_state(&name, &rt)?;
                let outputs = piped_res?;
                ctx.history.log_event(
                    &name,
                    "execution",
                    json!({ "code": piped, "outputs": outputs, "source": "piped" }),
                );
                exit_on_kernel_error(&outputs);
                return Ok(());
            }

            if let Err(e) = rt
                .execute_code_with_setup(
                    Some(repl_setup_py.as_str()),
                    None,
                    "",
                    false,
                    Some(30.0),
                    None,
                    None,
                )
                .await
            {
                match ctx.recover_401_or_prune_terminal(&s, &e).await {
                    Ok(Some(fresh)) => {
                        rt = ColabRuntime::new(
                            ctx.http.clone(),
                            &fresh.url,
                            &fresh.token,
                            fresh.kernel_id.clone(),
                            fresh.session_id.clone(),
                        );
                        if let Err(e2) = rt
                            .execute_code_with_setup(
                                Some(repl_setup_py.as_str()),
                                None,
                                "",
                                false,
                                Some(30.0),
                                None,
                                None,
                            )
                            .await
                        {
                            if is_terminal_error(&e2) {
                                eprintln!(
                                    "[colab] Session '{name}' appears to be lost (404/401). Cleaning up."
                                );
                                ctx.prune_session(&name);
                                std::process::exit(1);
                            }
                            return Err(e2);
                        }
                    }
                    Ok(None) => {
                        eprintln!(
                            "[colab] Session '{name}' appears to be lost (404/401). Cleaning up."
                        );
                        std::process::exit(1);
                    }
                    Err(()) => return Err(e),
                }
            }

            let new_kid = rt.kernel_id.clone();
            let new_sid = Some(rt.session_id.clone());

            ctx.store.update_session(&name, |entry| {
                entry.kernel_id = new_kid;
                entry.session_id = new_sid;
                entry.running = Some("repl".to_string());
            })?;
            let _running_guard = SessionRunningGuard::new(&ctx.store, &name);
            ctx.history.log_event(&name, "repl_started", json!({}));

            println!("Python 3 (Google Colab Runtime)\nType /quit to exit.");
            let mut rl = rustyline::DefaultEditor::new()?;

            loop {
                match rl.readline(">>> ") {
                    Ok(line) => {
                        let code = line.trim();
                        if code.is_empty() {
                            continue;
                        }
                        if matches!(
                            code.to_ascii_lowercase().as_str(),
                            "/quit" | "quit()" | "exit()"
                        ) {
                            break;
                        }
                        let _ = rl.add_history_entry(code);
                        let last_exec = (
                            "REPL".to_string(),
                            None,
                            Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                        );
                        let _ = ctx.store.update_session(&name, |entry| {
                            entry.last_execution = Some(last_exec);
                        });

                        let img_ref = output_image.as_deref();
                        let mut hook = |out: &Value| render_output_item(out, img_ref, false);
                        let step_res = rt
                            .execute_code(code, false, None, Some(&mut hook), None)
                            .await;
                        let _ = ctx.sync_runtime_kernel_state(&name, &rt);
                        match step_res {
                            Ok(outputs) => {
                                println!();
                                ctx.history.log_event(
                                    &name,
                                    "execution",
                                    json!({ "code": code, "outputs": outputs }),
                                );
                            }
                            Err(e) => eprintln!("[!] Execution failed: {e}"),
                        }
                    }
                    Err(rustyline::error::ReadlineError::Interrupted) => {
                        println!();
                        continue;
                    }
                    Err(rustyline::error::ReadlineError::Eof) => break,
                    Err(e) => {
                        eprintln!("[!] REPL Error: {e}");
                        break;
                    }
                }
            }

            let end_kid = rt.kernel_id;
            let end_sid = Some(rt.session_id);
            ctx.store.update_session(&name, |entry| {
                entry.running = None;
                entry.kernel_id = end_kid;
                entry.session_id = end_sid;
            })?;
            println!("[*] Goodbye!");
        }

        Commands::Run {
            session,
            hardware,
            keep,
            timeout,
            mut env,
            script,
            script_args,
        } => {
            if !script.is_file() {
                eprintln!("[colab] Script not found: {}", script.display());
                std::process::exit(2);
            }

            // Pull inline `--env KEY=VALUE` passed after script path just like run.py
            let mut forwarded = Vec::new();
            let mut i = 0;
            while i < script_args.len() {
                if script_args[i] == "--env" {
                    if i + 1 < script_args.len() {
                        env.push(script_args[i + 1].clone());
                        i += 2;
                    } else {
                        env.push(String::new());
                        i += 1;
                    }
                } else if let Some(rest) = script_args[i].strip_prefix("--env=") {
                    env.push(rest.to_string());
                    i += 1;
                } else {
                    forwarded.push(script_args[i].clone());
                    i += 1;
                }
            }

            let envs = parse_env_vars(&env);
            let name = session
                .unwrap_or_else(|| format!("run-{}", &Uuid::new_v4().simple().to_string()[..6]));

            let mut s = ctx
                .create_session(name.clone(), &hardware, Some("run"))
                .await?;
            eprintln!(
                "[colab] Session READY ({name}). Executing {}...",
                script.display()
            );

            let raw_file = fs::read_to_string(&script)?;
            let raw_body = strip_bom(&raw_file);
            let stripped_body = if raw_body.starts_with("#!") {
                raw_body.split_once('\n').map(|(_, r)| r).unwrap_or("")
            } else {
                raw_body
            };

            let basename = script
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let mut argv_vec = vec![basename.clone()];
            argv_vec.extend(forwarded);
            let run_base_setup = build_run_base_setup_py(&argv_vec);

            let stored_secrets = load_effective_secrets_for_account(
                &ctx.settings_store.load(),
                s.effective_account(),
            );
            let run_setup_py =
                build_silent_runtime_setup_py(&run_base_setup, &stored_secrets, &envs);
            let injected_keys: Vec<String> = {
                let mut set: BTreeSet<String> = stored_secrets.keys().cloned().collect();
                for (k, _) in &envs {
                    set.insert(k.clone());
                }
                set.into_iter().collect()
            };

            let payload = stripped_body.to_string();

            let mut rt = ColabRuntime::new(ctx.http.clone(), &s.url, &s.token, None, None);
            let mut exit_code = 0;
            let mut cleanup_reason = "run_completed";

            let exec_res: Result<()> = async {
                let _ = rt.create_kernel().await?;

                s.kernel_id = rt.kernel_id.clone();
                s.session_id = Some(rt.session_id.clone());
                let run_tag = format!("run({basename})");
                let last_exec = (
                    script.to_string_lossy().to_string(),
                    None,
                    Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                );
                s.running = Some(run_tag.clone());
                s.last_execution = Some(last_exec.clone());
                ctx.store.update_session(&name, |entry| {
                    entry.kernel_id = s.kernel_id.clone();
                    entry.session_id = s.session_id.clone();
                    entry.running = Some(run_tag);
                    entry.last_execution = Some(last_exec);
                })?;

                let mut hook = |out: &Value| render_output_item(out, None, true);
                let outputs = rt
                    .execute_code_with_setup(
                        Some(run_setup_py.as_str()),
                        None,
                        &payload,
                        false,
                        Some(timeout),
                        Some(&mut hook),
                        None,
                    )
                    .await?;

                exit_code = exit_code_from_outputs(&outputs);
                if exit_code != 0 {
                    cleanup_reason = "run_failed";
                }
                let mut run_ev = json!({ "code": payload, "outputs": outputs, "via": "run" });
                if !injected_keys.is_empty() {
                    run_ev["injected_keys"] = json!(injected_keys);
                }
                ctx.history.log_event(&name, "execution", run_ev);
                Ok(())
            }
            .await;

            if exec_res.is_err() {
                exit_code = 1;
                cleanup_reason = "run_failed";
            }

            s.running = None;
            let _ = ctx.store.update_session(&name, |entry| {
                entry.running = None;
            });

            if !keep {
                if let Err(e) = ctx.stop_one(&name, &s, cleanup_reason).await {
                    eprintln!(
                       "[colab] Failed to stop session '{name}' ({e}). Run `colab stop -s {name}` to retry."
                   );
                } else {
                    eprintln!("[colab] Session terminated.");
                }
            }

            exec_res?;
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
        }

        Commands::Install {
            session,
            requirement,
            packages,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            if packages.is_empty() && requirement.is_none() {
                eprintln!("[colab] No packages or requirements specified.");
                std::process::exit(1);
            }
            let s = ctx.require_fresh_session(&name).await?;
            let mut cmd_items = Vec::new();

            if let Some(req_file) = requirement {
                if !req_file.is_file() {
                    eprintln!(
                        "[colab] Requirements file '{}' not found locally.",
                        req_file.display()
                    );
                    std::process::exit(1);
                }
                let fname = req_file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let remote_path = format!("content/{fname}");
                let contents = ContentsClient::new(ctx.http.clone(), &s);
                contents.upload(&req_file, &remote_path).await?;
                cmd_items.push("-r".to_string());
                cmd_items.push(format!("/{remote_path}"));
            }
            cmd_items.extend(packages);

            let code = build_install_packages_py(&cmd_items);

            println!("[colab] Installing packages on {name} (preferring uv)...");
            ctx.store.update_session(&name, |entry| {
                entry.running = Some("automation(install)".to_string());
            })?;
            let _running_guard = SessionRunningGuard::new(&ctx.store, &name);
            ctx.history.log_event(
                &name,
                "automation",
                json!({ "op": "install", "code": code }),
            );

            let mut rt = ColabRuntime::new(
                ctx.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );
            let mut hook = |out: &Value| render_output_item(out, None, false);
            let result = rt
                .execute_code(&code, false, None, Some(&mut hook), None)
                .await;
            let new_kid = rt.kernel_id;
            let new_sid = Some(rt.session_id);
            ctx.store.update_session(&name, |entry| {
                entry.running = None;
                entry.kernel_id = new_kid;
                entry.session_id = new_sid;
            })?;
            let outputs = result?;
            ctx.history.log_event(
                &name,
                "automation_result",
                json!({ "op": "install", "outputs": outputs }),
            );

            exit_on_kernel_error(&outputs);
        }
        _ => unreachable!("routed by run_async"),
    }
    Ok(())
}
