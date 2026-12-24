#![allow(unused_imports)]
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use fs2::FileExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::runtime::ColabRuntime;

type LiveCredMap = std::collections::HashMap<String, (String, String)>;
static LIVE_CRED_BY_URL: std::sync::OnceLock<std::sync::Mutex<LiveCredMap>> =
    std::sync::OnceLock::new();

fn live_cred_store() -> &'static std::sync::Mutex<LiveCredMap> {
    LIVE_CRED_BY_URL.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub fn update_live_session_creds(
    session_name: &str,
    seed_url: &str,
    fresh_url: &str,
    fresh_token: &str,
) {
    if let Ok(mut map) = live_cred_store().lock() {
        let pair = (fresh_url.to_string(), fresh_token.to_string());
        map.insert(session_name.to_string(), pair.clone());
        map.insert(seed_url.to_string(), pair.clone());
        map.insert(fresh_url.to_string(), pair);
    }
}

pub fn resolve_live_creds_for_url(seed_url: &str, seed_token: &str) -> (String, String) {
    if let Ok(map) = live_cred_store().lock() {
        if let Some(found) = map.get(seed_url) {
            return found.clone();
        }
    }
    (seed_url.to_string(), seed_token.to_string())
}

pub fn resolve_live_creds_for_session(
    session_name: &str,
    seed_url: &str,
    seed_token: &str,
) -> (String, String) {
    if let Ok(map) = live_cred_store().lock() {
        if let Some(found) = map.get(session_name).or_else(|| map.get(seed_url)) {
            return found.clone();
        }
    }
    (seed_url.to_string(), seed_token.to_string())
}

pub fn is_runtime_keepalive_enabled() -> bool {
    match std::env::var("COLAB_KEEPALIVE") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

pub(crate) fn build_keepalive_api_url(base_url: &str, api_path: &str, proxy_token: &str) -> String {
    let trimmed_base = base_url.trim_end_matches('/');
    let rel = api_path.trim_start_matches('/');
    if let Ok(mut parsed) = url::Url::parse(trimmed_base) {
        let prefix = parsed.path().trim_end_matches('/');
        parsed.set_path(&format!("{prefix}/{rel}"));
        parsed
            .query_pairs_mut()
            .append_pair("authuser", "0")
            .append_pair("colab-runtime-proxy-token", proxy_token);
        return parsed.into();
    }
    format!("{trimmed_base}/{rel}?authuser=0")
}

pub async fn touch_runtime_keepalive(session_name: &str, params: &PadKernelParams) -> bool {
    let (url_cl, tok_cl) = if let Ok(map) = live_cred_store().lock() {
        map.get(session_name)
            .or_else(|| map.get(&params.url))
            .cloned()
            .unwrap_or_else(|| (params.url.clone(), params.token.clone()))
    } else {
        (params.url.clone(), params.token.clone())
    };

    let api_sessions = build_keepalive_api_url(&url_cl, "/api/sessions", &tok_cl);
    let sessions_ok = params
        .http
        .get(&api_sessions)
        .header("X-Colab-Runtime-Proxy-Token", &tok_cl)
        .header("X-Colab-Client-Agent", crate::client::COLAB_CLIENT_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);

    let api_kernels = build_keepalive_api_url(&url_cl, "/api/kernels", &tok_cl);
    let Ok(resp) = params
        .http
        .get(&api_kernels)
        .header("X-Colab-Runtime-Proxy-Token", &tok_cl)
        .header("X-Colab-Client-Agent", crate::client::COLAB_CLIENT_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let kernels: Vec<Value> = resp.json().await.unwrap_or_default();

    let kid_cl = params.kernel_id.lock().ok().and_then(|g| g.clone());
    let busy_kernel = kernels.iter().find(|k| {
        matches!(
            k.get("execution_state").and_then(Value::as_str),
            Some("busy" | "starting")
        )
    });
    if let Some(bk) = busy_kernel {
        if kid_cl.is_none() {
            if let Some(id) = bk.get("id").and_then(Value::as_str) {
                if let Ok(mut guard) = params.kernel_id.lock() {
                    *guard = Some(id.to_string());
                }
            }
        }
        return true;
    }

    let target_kernel = kid_cl
        .as_deref()
        .and_then(|id| {
            kernels
                .iter()
                .find(|k| k.get("id").and_then(Value::as_str) == Some(id))
        })
        .or_else(|| kernels.first());

    if let Some(k) = target_kernel {
        if let Some(found_id) = k.get("id").and_then(Value::as_str) {
            let mut rt = ColabRuntime::new(
                params.http.clone(),
                &url_cl,
                &tok_cl,
                Some(found_id.to_string()),
                params.session_id.clone(),
            );
            let exec_ok = rt
                .execute_code_with_cold_prelude(
                    Some(cached_kernel_ctl_seed_prelude()),
                    "pass",
                    true,
                    Some(15.0),
                    None,
                    None,
                )
                .await
                .is_ok();
            let active_kid = rt.kernel_id.clone();
            if active_kid.as_deref() != Some(found_id) {
                let now_seeded = exec_ok && active_kid.is_some();
                params
                    .kernel_ctl_seeded
                    .store(now_seeded, Ordering::Relaxed);
                if let Ok(mut guard) = params.kernel_id.lock() {
                    *guard = active_kid.clone();
                }
                params.persist_kernel_state(
                    &url_cl,
                    active_kid.as_deref(),
                    Some(&rt.session_id),
                    now_seeded.then_some(CURRENT_PAD_CTL_REV),
                );
            } else if exec_ok && kid_cl.is_none() {
                if let Ok(mut guard) = params.kernel_id.lock() {
                    *guard = Some(found_id.to_string());
                }
            }
            return exec_ok;
        }
    }

    if sessions_ok
        && try_connect_existing_bridge(&params.http, session_name)
            .await
            .is_some()
    {
        return true;
    }

    let mut fresh_rt = ColabRuntime::new(
        params.http.clone(),
        &url_cl,
        &tok_cl,
        None,
        params.session_id.clone(),
    );
    if fresh_rt
        .execute_code_with_cold_prelude(
            Some(cached_kernel_ctl_seed_prelude()),
            "pass",
            true,
            Some(15.0),
            None,
            None,
        )
        .await
        .is_err()
    {
        return false;
    }
    let Some(new_kid) = fresh_rt.kernel_id.clone() else {
        return false;
    };
    let fresh_sid = fresh_rt.session_id.clone();
    params.kernel_ctl_seeded.store(true, Ordering::Relaxed);
    params.persist_kernel_state(
        &url_cl,
        Some(&new_kid),
        Some(&fresh_sid),
        Some(CURRENT_PAD_CTL_REV),
    );
    if let Ok(mut guard) = params.kernel_id.lock() {
        *guard = Some(new_kid);
    }
    true
}
