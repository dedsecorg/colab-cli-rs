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

use crate::helpers::*;

#[derive(Parser)]
#[command(
    name = "colab",
    version,
    about = "Colab CLI (Native Windows Rust Edition)"
)]
pub(crate) struct Cli {
    /// Path to client OAuth config JSON file
    #[arg(short = 'c', long = "client-oauth-config", global = true)]
    pub(crate) client_oauth_config: Option<String>,

    /// Path to session state file (~/.config/colab-cli/sessions.json)
    #[arg(long, global = true)]
    pub(crate) config: Option<PathBuf>,

    /// Log all diagnostic output to stderr
    #[arg(long, global = true)]
    pub(crate) logtostderr: bool,

    /// Authentication strategy: 'oauth2' or 'adc'
    #[arg(long, value_enum, default_value_t = AuthProvider::Oauth2, global = true, ignore_case = true)]
    pub(crate) auth: AuthProvider,

    /// Use the Colab Public API (colaboratory.googleapis.com)
    #[arg(long, global = true)]
    pub(crate) public_api: bool,

    /// Force the legacy Colab Tunnel API (colab.research.google.com)
    #[arg(long, global = true)]
    pub(crate) no_public_api: bool,

    /// Google account alias or email to operate as (overrides preferred_user / last_user)
    #[arg(short = 'u', long = "user", env = "COLAB_USER", global = true)]
    pub(crate) user: Option<String>,

    /// Optional HTTP, HTTPS, SOCKS5, or SOCKS5h proxy URL
    #[arg(long, env = "COLAB_PROXY", global = true)]
    pub(crate) proxy: Option<String>,

    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

#[derive(Clone)]
pub(crate) struct AcceleratorChain(pub(crate) Vec<Accelerator>);

#[derive(clap::Args)]
pub(crate) struct HardwareArgs {
    /// GPU accelerator or ordered fallback chain (e.g. A100,L4,T4)
    #[arg(long, conflicts_with = "tpu", value_parser = |raw: &str| client::parse_gpu_chain(raw).map(AcceleratorChain))]
    pub(crate) gpu: Option<AcceleratorChain>,
    /// TPU accelerator or ordered fallback chain (e.g. v6e1,v5e1)
    #[arg(long, value_parser = |raw: &str| client::parse_tpu_chain(raw).map(AcceleratorChain))]
    pub(crate) tpu: Option<AcceleratorChain>,
    /// Request High-RAM on CPU, T4, or A100
    #[arg(long)]
    pub(crate) high_mem: bool,
    /// Additional attempts per accelerator (default: 1)
    #[arg(long, env = "COLAB_CLI_ASSIGN_RETRIES")]
    pub(crate) retries: Option<u32>,
    /// Maximum seconds to keep polling unavailable pools (0 disables waiting)
    #[arg(long, default_value_t = 0.0, value_parser = parse_timeout_secs, allow_negative_numbers = true)]
    pub(crate) wait: f64,
}

impl HardwareArgs {
    pub(crate) fn allocation_options_set(&self) -> bool {
        self.gpu.is_some()
            || self.tpu.is_some()
            || self.high_mem
            || self.retries.is_some()
            || self.wait > 0.0
    }

    pub(crate) fn targets(&self) -> Vec<AllocationTarget> {
        let (variant, choices) = if let Some(gpu) = &self.gpu {
            (Variant::Gpu, gpu.0.as_slice())
        } else if let Some(tpu) = &self.tpu {
            (Variant::Tpu, tpu.0.as_slice())
        } else {
            (Variant::Default, &[Accelerator::NONE][..])
        };
        choices
            .iter()
            .map(|&accelerator| AllocationTarget::new(variant, accelerator, self.high_mem))
            .collect()
    }
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum PadAction {
    /// Show remote scratchpad toolchain versions, vCPUs, free disk, and workspace files
    Status,
    /// Install or switch prebuilt toolchains (e.g. zig@latest, rust@1.85.0, rust@win, c@zig, node@22, python@3.12)
    Use {
        #[arg(required = true)]
        specs: Vec<String>,
    },
    /// Install packages (crate:name, binstall:bin, npm:pkg, pypi:pkg, gh:owner/repo, zig:url)
    Add {
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Shallow git clone (--depth 1) a GitHub repository into /content/scratch/work
    Clone { repo: String, dir: Option<String> },
    /// Scaffold a starter project in /content/scratch/work (rust, zig, c, cuda, node, python)
    Init {
        template: String,
        name: Option<String>,
    },
    /// Run a throttled build/test command inside /content/scratch/work
    #[command(trailing_var_arg = true)]
    Run {
        /// Cross-compile for Windows (host x86_64 or ARM64; override via COLAB_PAD_WIN_ARCH=x64|arm64) using zig-cc
        #[arg(long = "win")]
        windows_target: bool,
        /// Automatically pull clean sources & release binaries to .colab/pad on exit 0
        #[arg(long = "pull")]
        auto_pull: bool,
        #[arg(required = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Push clean local files to /content/scratch/work (skipping target/, node_modules/, .venv/)
    Push {
        local: Option<String>,
        remote: Option<String>,
    },
    /// Pull clean sources and built release binaries from /content/scratch/work to .colab/pad
    Pull {
        remote: Option<String>,
        local: Option<String>,
    },
    /// List files inside /content/scratch/work
    Ls { subpath: Option<String> },
    /// Wipe /content/scratch/work while keeping prebuilt toolchains warm
    Clean,
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum DevAction {
    /// Inspect active Colab session, live scratchpad mux bridge, keepalive, and local .colab/pad binaries
    Status {
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Emit machine-readable JSON output for coding agents and scripts
        #[arg(long)]
        json: bool,
    },
    /// Run a remote bash/toolchain command inside /content/scratch/work (agent-friendly raw or --json output)
    #[command(trailing_var_arg = true)]
    Exec {
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Emit machine-readable JSON output for coding agents and scripts
        #[arg(long)]
        json: bool,
        /// Cross-compile for Windows (host x86_64 or ARM64; override via COLAB_PAD_WIN_ARCH=x64|arm64) using zig-cc-win / zig-cxx-win
        #[arg(long = "win")]
        windows_target: bool,
        /// Automatically pull clean sources & built Windows .exe/.dll artifacts to .colab/pad on exit 0
        #[arg(long = "pull")]
        auto_pull: bool,
        /// Optional relative subdirectory inside /content/scratch/work
        #[arg(long)]
        workdir: Option<String>,
        /// Timeout in seconds (10..=1800)
        #[arg(long, default_value_t = 180)]
        timeout: u64,
        #[arg(required = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Execute a local Windows command inside .colab/pad (or workspace root with --root) with optional bidirectional sync
    #[command(trailing_var_arg = true)]
    Win {
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Emit machine-readable JSON output for coding agents and scripts
        #[arg(long)]
        json: bool,
        /// Pull clean sources and Windows .exe/.dll artifacts from Colab before executing
        #[arg(long = "pull")]
        pull_before: bool,
        /// Push clean source/data files from .colab/pad up to Colab after executing
        #[arg(long = "push")]
        push_after: bool,
        /// Execute relative to the repository workspace root instead of .colab/pad
        #[arg(long = "root")]
        root_mode: bool,
        /// Optional relative subdirectory inside .colab/pad (or workspace root when --root is passed)
        #[arg(long)]
        workdir: Option<String>,
        /// Optional relative subpath in /content/scratch/work to scope --pull / --push
        #[arg(long = "sync-subpath")]
        sync_subpath: Option<String>,
        /// Timeout in seconds (10..=1800)
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        #[arg(required = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateToggleMode {
    On,
    Off,
    Toggle,
}

impl UpdateToggleMode {
    pub(crate) fn as_option_bool(self) -> Option<bool> {
        match self {
            Self::On => Some(true),
            Self::Off => Some(false),
            Self::Toggle => None,
        }
    }
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateAction {
    /// Show current version, auto-update toggle, last check timestamp, and binary path
    Status {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Enable, disable, or inspect persistent automatic background updates in ~/.config/colab-cli/settings.json
    Auto {
        #[arg(value_enum)]
        mode: Option<UpdateToggleMode>,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Check for updates now, or toggle periodic 6h background update checks in ~/.config/colab-cli/settings.json
    Check {
        #[arg(value_enum)]
        mode: Option<UpdateToggleMode>,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub(crate) enum SecretAction {
    /// Store an encrypted secret in the OS keyring for `os.environ` and `google.colab.userdata.get()`
    Set {
        key: String,
        value: Option<String>,
        /// Read the secret value from stdin (strips a single trailing CR/LF)
        #[arg(long)]
        stdin: bool,
        /// Store in the global secret scope instead of the active account scope
        #[arg(long)]
        global: bool,
    },
    /// List configured secret keys and scopes (never prints secret values)
    #[command(visible_alias = "ls")]
    List {
        /// List only global-scope secrets instead of merged effective secrets for the active account
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect a secret's scope or print its raw value with --reveal
    Get {
        key: String,
        /// Print the plaintext secret value to stdout
        #[arg(long)]
        reveal: bool,
        /// Read strictly from the global secret scope (bypassing any per-account override)
        #[arg(long)]
        global: bool,
    },
    /// Remove a secret from the OS keyring and settings index
    #[command(visible_aliases = ["delete", "unset"])]
    Rm {
        key: String,
        /// Remove from the global secret scope instead of the active account scope
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub(crate) enum AuthAction {
    /// Show active account identity, resolution source, scopes, expiry, and quota project
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Sign in with Google OAuth2 and save credentials to a profile slot in the OS keyring
    Login {
        /// Optional profile alias (e.g. 'work' or 'personal'); derived from email if omitted
        #[arg(long)]
        alias: Option<String>,
        /// Pin this account as persistent `preferred_user` in settings.json
        #[arg(long)]
        prefer: bool,
        /// Use copy-paste headless authorization instead of opening a local browser callback
        #[arg(long)]
        no_browser: bool,
    },
    /// List all configured Google accounts and active session counts
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Switch active `last_user` (or persistent `preferred_user` with --prefer) to an alias or email
    Switch {
        account: String,
        /// Also pin as persistent `preferred_user`
        #[arg(long)]
        prefer: bool,
    },
    /// Set or clear persistent `preferred_user` in settings.json
    Prefer {
        account: Option<String>,
        /// Clear `preferred_user` so resolution falls back to `last_user` / `default`
        #[arg(long)]
        clear: bool,
    },
    /// Sign out an account (or --all accounts) from the OS keyring
    Logout {
        account: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Print a fresh OAuth2/ADC bearer access token to stdout
    Token,
    /// Run `google.colab.auth.authenticate_user()` inside a remote Colab VM
    Vm {
        #[arg(short = 's', long)]
        session: Option<String>,
    },
    /// Manage OS-keyring secrets automatically injected into `os.environ` & `google.colab.userdata`
    #[command(visible_aliases = ["secrets", "userdata", "env"])]
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Create a new Colab session
    #[command(visible_alias = "start")]
    New {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[command(flatten)]
        hardware: HardwareArgs,
    },
    /// Attach to an already-running remote Colab runtime (e.g. from browser) and bind its live kernel
    Attach {
        /// Remote runtime endpoint ID or unique prefix (auto-selects if exactly 1 untracked VM exists)
        endpoint: Option<String>,
        /// Local session alias to assign (auto-generated if omitted)
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// List active sessions (reconciled against remote server for the active account)
    Sessions {
        /// Also display locally tracked sessions belonging to other configured accounts
        #[arg(long)]
        all_accounts: bool,
    },
    /// Show session status
    Status {
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Display locally tracked sessions across all configured accounts
        #[arg(long)]
        all_accounts: bool,
    },
    /// List supported Colab accelerator variants and machine shapes (including G4 Blackwell)
    Specs {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Remote Linux/CUDA coding scratchpad on Colab (/content/scratch/work <-> .colab/pad)
    Pad {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(short = 'i', long)]
        identity: Option<String>,
        #[command(subcommand)]
        action: Option<PadAction>,
    },
    /// Developer Mode diagnostics & headless agent execution across Colab scratchpad and local Windows host
    Dev {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(short = 'i', long)]
        identity: Option<String>,
        /// Emit machine-readable JSON output for coding agents and scripts
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<DevAction>,
    },
    /// Stop a session (by name or endpoint ID/prefix), or all tracked and untracked sessions with --all
    Stop {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Restart a session's kernel
    #[command(name = "restart-kernel")]
    RestartKernel {
        #[arg(short = 's', long)]
        session: Option<String>,
    },
    /// Execute code or a notebook (.py / .ipynb / -e / --code / stdin) in a session
    Exec {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Inline Python snippet to execute directly in RAM without a file or stdin pipe
        #[arg(short = 'e', long = "code", conflicts_with = "file")]
        code: Option<String>,
        #[arg(long)]
        output_image: Option<PathBuf>,
        #[arg(long, default_value_t = 30.0, value_parser = parse_timeout_secs, allow_negative_numbers = true)]
        timeout: f64,
        #[arg(long)]
        env: Vec<String>,
    },
    /// Start an interactive Python REPL on the remote runtime
    Repl {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(long)]
        output_image: Option<PathBuf>,
    },
    /// Run a Python script on a fresh Colab VM, then release the VM
    #[command(trailing_var_arg = true)]
    Run {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[command(flatten)]
        hardware: HardwareArgs,
        #[arg(long)]
        keep: bool,
        #[arg(long, default_value_t = 30.0, value_parser = parse_timeout_secs, allow_negative_numbers = true)]
        timeout: f64,
        #[arg(long)]
        env: Vec<String>,
        script: PathBuf,
        #[arg(allow_hyphen_values = true)]
        script_args: Vec<String>,
    },
    /// Interactive streaming chat with a Colab-hosted or local OpenAI-compatible LLM
    Chat {
        /// Session name (if omitted, shows an interactive session selector)
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Optional SSH private key path for auto-tunneling
        #[arg(short = 'i', long)]
        identity: Option<String>,
        /// Local forwarded port for the OpenAI-compatible server
        #[arg(long, default_value_t = 9931)]
        port: u16,
        /// Remote loopback port on the Colab VM
        #[arg(long, default_value_t = 9931)]
        remote_port: u16,
        /// Optional in-RAM system prompt
        #[arg(long)]
        system: Option<String>,
        /// Run a single streamed prompt and exit instead of entering the REPL
        #[arg(short = 'p', long)]
        prompt: Option<String>,
        /// Max tokens to generate (-1 for unlimited up to context window)
        #[arg(long, default_value_t = -1, allow_negative_numbers = true)]
        max_tokens: i64,
        /// Sampling temperature
        #[arg(long, default_value_t = 0.2)]
        temperature: f64,
        /// Pinned KV-prefix context directory (defaults to .colab/context if present)
        #[arg(long)]
        preset_dir: Option<PathBuf>,
        /// Disable automatic loading of pinned preset directory
        #[arg(long)]
        no_preset: bool,
        /// Max bytes per turn for @file / @folder expansion
        #[arg(long, default_value_t = 65536)]
        max_attach_bytes: usize,
        /// Resume from a saved Markdown transcript (defaults to .colab/transcripts/latest.md if flag is passed without a value)
        #[arg(long, num_args = 0..=1, default_missing_value = "latest")]
        resume: Option<String>,
        /// Connect directly to a custom OpenAI-compatible base URL or host:port (skips Colab SSH tunneling)
        #[arg(long)]
        endpoint: Option<String>,
        /// Reasoning / thinking display & budget mode: on, hide, or off (defaults to settings.json `chat_thinking` or `on`)
        #[arg(long, value_parser = ["on", "hide", "off"])]
        think: Option<String>,
        /// Enable autonomous read-only GitHub & web lookup tools (gh_view, web_read, web_search)
        #[arg(
            long,
            value_parser = ["on", "off"],
            num_args = 0..=1,
            default_missing_value = "on"
        )]
        web: Option<String>,
        /// Enable Developer Mode per-hop tool telemetry (`on` or `off`, env COLAB_DEV=0|1)
        #[arg(
            long,
            value_parser = ["on", "off"],
            num_args = 0..=1,
            default_missing_value = "on"
        )]
        dev: Option<String>,
    },
    /// Connect to a Colab runtime via SSH (or run as OpenSSH ProxyCommand)
    #[command(trailing_var_arg = true)]
    Ssh {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(long)]
        proxy_mode: bool,
        #[arg(short = 'i', long)]
        identity: Option<String>,
        #[command(flatten)]
        hardware: HardwareArgs,
        #[arg(long)]
        rm: bool,
        #[arg(long)]
        force: bool,
        #[arg(long = "colab-internal-mode", hide = true, default_value = "proxy")]
        ssh_mode: String,
        #[arg(allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// List files in a session
    Ls {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(default_value = "content")]
        path: String,
    },
    /// Remove a remote file
    Rm {
        #[arg(short = 's', long)]
        session: Option<String>,
        path: String,
    },
    /// Upload a local file to a session
    Upload {
        #[arg(short = 's', long)]
        session: Option<String>,
        local_path: PathBuf,
        remote_path: String,
    },
    /// Download a file from a session
    Download {
        #[arg(short = 's', long)]
        session: Option<String>,
        remote_path: String,
        local_path: PathBuf,
    },
    /// Edit a remote file in your local Windows editor (%EDITOR% or notepad.exe)
    Edit {
        #[arg(short = 's', long)]
        session: Option<String>,
        remote_path: String,
    },
    /// Install Python packages on the VM (prefers uv, falls back to pip)
    Install {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(short = 'r', long)]
        requirement: Option<PathBuf>,
        packages: Vec<String>,
    },
    /// Mount Google Drive on the VM (/content/drive)
    Drivemount {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(default_value = "/content/drive")]
        path: String,
        /// Pass `force_remount=True` to `google.colab.drive.mount`
        #[arg(long)]
        force_remount: bool,
        /// Per-step Drive mount timeout in seconds forwarded as `timeout_ms` (0 disables outer timeout and grants 1h in-kernel)
        #[arg(long, default_value_t = 120.0, value_parser = parse_timeout_secs, allow_negative_numbers = true)]
        timeout: f64,
    },
    /// Manage Google OAuth2 accounts, OS-keyring secrets (`userdata`), or authenticate inside a VM
    Auth {
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Emit machine-readable JSON output (for `status`)
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<AuthAction>,
    },
    /// Manage encrypted OS-keyring secrets (`google.colab.userdata` / `os.environ`)
    #[command(visible_aliases = ["secrets", "userdata"])]
    Secret {
        /// Emit machine-readable JSON output (for `list`)
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Configure and verify a Google Cloud quota project for the Colab Public API
    #[command(name = "init-gcp-project-for-public-api")]
    InitGcpProjectForPublicApi {
        /// Google Cloud project ID (falls back to COLAB_QUOTA_PROJECT, `gcloud`, or Cloud Resource Manager REST API)
        #[arg(long)]
        project: Option<String>,
        /// Save project ID globally instead of scoping it to the active account
        #[arg(long)]
        global: bool,
        /// Enable `colaboratory.googleapis.com` via `gcloud` (or Service Usage REST API if `gcloud` is absent)
        #[arg(long)]
        enable_api: bool,
        /// Print planned actions without writing settings or enabling services
        #[arg(long)]
        dry_run: bool,
    },
    /// Show account compute-unit usage rate and balance
    Usage {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Print a browser URL that connects to an existing session
    Url {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(long, default_value = "https://colab.research.google.com", value_parser = normalize_colab_host)]
        host: String,
        #[arg(long)]
        open: bool,
    },
    /// Manage and view session history logs
    Log {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(short = 'n', long)]
        lines: Option<usize>,
        #[arg(short = 't', long = "type")]
        event_type: Option<String>,
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },
    /// Open the Colab signup page to manage compute units
    Pay,
    /// Check for updates, self-update colab.exe with SHA-256 verification, or toggle persistent auto-update
    #[command(visible_alias = "self-update")]
    Update {
        /// Only check whether a newer release is available without modifying colab.exe
        #[arg(long)]
        check: bool,
        /// Reinstall even if the target release matches the current version
        #[arg(short = 'f', long)]
        force: bool,
        /// Install or check a specific release tag (e.g. v0.5.3) instead of the latest release
        #[arg(long)]
        target: Option<String>,
        /// Upgrade via `winget upgrade --id dedsecorg.ColabCli` instead of in-place self-swap
        #[arg(long)]
        winget: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<UpdateAction>,
    },
    /// Sign out by clearing local OAuth2 credentials for the active (or specified) account
    Logout {
        /// Optional account alias or email to sign out
        account: Option<String>,
        /// Sign out all configured accounts
        #[arg(long)]
        all: bool,
    },
    /// Show the version of Colab CLI
    Version,
    /// Print the bundled README documentation
    #[command(visible_alias = "README")]
    Readme,
    /// Print the bundled Colab operator skill
    #[command(visible_alias = "SKILL")]
    Skill,
    /// Generate shell tab-completion scripts (powershell, bash, zsh, fish, elvish)
    Completions {
        /// Target shell
        shell: clap_complete::Shell,
    },
    /// Print active credentials' identity, resolution source, scopes, quota project, and expiry
    Whoami {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Probe whether active credentials can access Colab Public and Tunnel APIs
    #[command(name = "test-public-api")]
    TestPublicApi {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
}
