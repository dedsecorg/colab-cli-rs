#![allow(dead_code, unused_imports)]

use anyhow::{bail, Result};

mod batch;
mod bridge;
mod ctl;
mod keepalive;
mod specs;
mod sync;
mod tools;
mod transport;
mod win_local;

#[cfg(test)]
mod tests;

pub use self::batch::{
    expand_chat_command_batch, filter_sse_chunk_emojis, is_emoji_char, is_known_chat_slash_cmd,
    split_multiline_leading_slash_cmd, strip_emojis, EmojiStreamFilter,
};
pub use self::bridge::{
    bridge_state_file_path_in, build_remote_bridge_launch_cmd, clear_local_pad_bridge_info,
    clear_local_pad_bridge_tunnel_endpoint, clear_local_pad_bridge_tunnel_endpoint_at,
    is_local_loopback_bridge_endpoint, is_pad_bridge_healthy, load_or_generate_pad_bridge_token,
    load_or_prepare_pad_bridge_state_at, load_persisted_pad_kernel_ids,
    persist_pad_kernel_state_at, probe_bridge_descriptor, probe_bridge_descriptor_with_runtime,
    read_pad_bridge_state_at, save_local_pad_bridge_info, save_local_pad_bridge_info_at,
    try_connect_existing_bridge, try_update_pad_bridge_state_at, update_pad_bridge_state_at,
    PadBridgeLocalState,
};
pub use self::ctl::{
    bootstrap_remote_bridge_via_kernel, build_autowarm_shell_cmd, build_pad_init_shell_cmd,
    build_pad_run_shell_cmd, build_pad_run_shell_cmd_for_arch, ensure_ctl_script,
    generate_remote_pad_ctl_script, invalidate_ctl_script_cache, resolve_pad_windows_arch,
    resolve_pad_windows_arch_from, trigger_autowarm,
};
pub(crate) use self::keepalive::build_keepalive_api_url;
pub use self::keepalive::{
    is_runtime_keepalive_enabled, resolve_live_creds_for_session, resolve_live_creds_for_url,
    touch_runtime_keepalive, update_live_session_creds,
};
pub use self::specs::{
    format_pad_help, PadPackageSpec, PadReplCommand, PadTemplate, ToolchainKind, ToolchainSpec,
};
pub use self::sync::{
    build_ustar_tar_in_ram, collect_local_pad_push_entries, collect_local_sync_files,
    is_ignored_sync_dir, parse_ustar_tar_in_ram, pull_files_from_pad, push_files_to_pad,
    push_local_pad_dir_to_remote, PadPushEntry,
};
pub use self::tools::{
    execute_pad_repl_command, execute_pad_tool, pad_tool_definitions, summarize_pad_tool_args,
};
pub use self::transport::{
    build_supervised_ssh_remote_cmd, ExecOutput, PadKernelParams, PadTransport,
    PadTransportPreference, SSH_PGID_SUPERVISOR_PY,
};
pub use self::win_local::{
    execute_win_tool, execute_win_tool_detailed, execute_win_tool_with_options,
    execute_win_tool_with_timeout, format_dev_help, format_local_win_status, format_win_help,
    inspect_local_pad_sandbox, summarize_win_tool_args, win_tool_definitions,
    win_tool_definitions_for_mode, DevReplCommand, WinReplCommand,
};

use self::bridge::bridge_state_file_path;
#[allow(unused_imports)]
use self::specs::{is_safe_pkg_token, is_safe_version_token};
#[cfg(test)]
use self::sync::filter_pulled_pad_tar_entries;
#[cfg(test)]
use self::transport::build_kernel_exec_python_code;
use self::transport::cached_kernel_ctl_seed_prelude;
#[cfg(test)]
use self::win_local::read_pipe_capped;
use self::win_local::{kill_windows_process_tree_by_pid, ChildTreeKillGuard};

pub const REMOTE_PAD_ROOT: &str = "/content/scratch";
pub const REMOTE_PAD_WORK: &str = "/content/scratch/work";
pub const REMOTE_PAD_TC: &str = "/content/scratch/.toolchains";
pub const REMOTE_PAD_LOCK: &str = "/content/scratch/.toolchains/.lock";
pub const REMOTE_PAD_READY: &str = "/content/scratch/.toolchains/.ready";
pub const REMOTE_PAD_SCRIPT: &str = "/content/scratch/.toolchains/pad-ctl.sh";
pub const REMOTE_PAD_LOG: &str = "/content/scratch/.toolchains/bootstrap.log";
pub const REMOTE_PAD_BRIDGE_PORT: u16 = 9932;
pub const CURRENT_PAD_CTL_REV: &str = "pad-ctl-v8 (rev 12)";

pub fn generate_pad_bridge_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

pub const LOCAL_PAD_DEFAULT_DIR: &str = ".colab/pad";

const PAD_TOOL_MAX_OUTPUT_BYTES: usize = 24 * 1024;
const PAD_SYNC_MAX_BYTES: u64 = 48 * 1024 * 1024;

const IGNORED_SYNC_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".colab",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".zig-cache",
    "zig-cache",
    ".next",
    ".nuxt",
    ".turbo",
    "CMakeFiles",
];

pub fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

pub fn validate_safe_rel_path(raw: &str) -> Result<String> {
    let norm = raw.trim().replace('\\', "/");
    if norm.is_empty() || norm == "." {
        return Ok(String::new());
    }
    if norm.starts_with('/') || norm.contains(':') || norm.chars().any(|c| c.is_control()) {
        bail!("Unsafe scratchpad relative path '{raw}': absolute or control paths are blocked.");
    }
    let mut clean_segs = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            bail!("Unsafe scratchpad path segment in '{raw}'.");
        }
        clean_segs.push(seg);
    }
    Ok(clean_segs.join("/"))
}

pub const DEFAULT_PAD_EXEC_TIMEOUT_SECS: u64 = 180;
pub const DEFAULT_WIN_EXEC_TIMEOUT_SECS: u64 = 120;

pub fn clamp_tool_timeout_secs(raw: Option<u64>, default_secs: u64) -> u64 {
    raw.unwrap_or(default_secs).clamp(10, 1800)
}
