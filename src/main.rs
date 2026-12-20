mod auth;
pub mod browse;
mod chat;
mod client;
mod pad;
mod runtime;
mod ssh;
mod state;
mod update;

use anyhow::{Context, Result};
use auth::{
    clear_oauth_token_for_account, fetch_tokeninfo, get_access_token_for_account,
    get_secret_from_keyring, has_keyring_token_for_account, list_global_secrets,
    list_secrets_for_account, load_effective_secrets_for_account, login_oauth_account,
    quota_project_for_account, remove_secret_value, resolve_account_identifier,
    resolve_active_account, set_secret_value, AuthProvider, ResolvedAccount,
};
use chrono::{Duration, Local, Utc};
use clap::{CommandFactory, Parser, Subcommand};
use client::{
    format_usage_report, hardware_label, shape_display_label, Accelerator, AllocationTarget,
    AssignPolicy, ColabClient, ContentsClient, HttpStatusError, Variant,
};
use regex::Regex;
use reqwest::{Client, StatusCode};
use runtime::{
    exit_code_from_outputs, is_terminal_error, is_unauthorized_error, render_output_item,
    select_attachable_kernel, ColabRuntime,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use state::{HistoryLogger, SessionState, SettingsStore, StateStore, DEFAULT_USER_ID};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

const BUNDLED_README: &str = include_str!("../README.md");
const BUNDLED_SKILL: &str = include_str!("../SKILL.md");

#[derive(Parser)]
#[command(
    name = "colab",
    version,
    about = "Colab CLI (Native Windows Rust Edition)"
)]
struct Cli {
    /// Path to client OAuth config JSON file
    #[arg(short = 'c', long = "client-oauth-config", global = true)]
    client_oauth_config: Option<String>,

    /// Path to session state file (~/.config/colab-cli/sessions.json)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Log all diagnostic output to stderr
    #[arg(long, global = true)]
    logtostderr: bool,

    /// Authentication strategy: 'oauth2' or 'adc'
    #[arg(long, value_enum, default_value_t = AuthProvider::Oauth2, global = true, ignore_case = true)]
    auth: AuthProvider,

    /// Use the Colab Public API (colaboratory.googleapis.com)
    #[arg(long, global = true)]
    public_api: bool,

    /// Force the legacy Colab Tunnel API (colab.research.google.com)
    #[arg(long, global = true)]
    no_public_api: bool,

    /// Google account alias or email to operate as (overrides preferred_user / last_user)
    #[arg(short = 'u', long = "user", env = "COLAB_USER", global = true)]
    user: Option<String>,

    /// Optional HTTP, HTTPS, SOCKS5, or SOCKS5h proxy URL
    #[arg(long, env = "COLAB_PROXY", global = true)]
    proxy: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone)]
struct AcceleratorChain(Vec<Accelerator>);

#[derive(clap::Args)]
struct HardwareArgs {
    /// GPU accelerator or ordered fallback chain (e.g. A100,L4,T4)
    #[arg(long, conflicts_with = "tpu", value_parser = |raw: &str| client::parse_gpu_chain(raw).map(AcceleratorChain))]
    gpu: Option<AcceleratorChain>,
    /// TPU accelerator or ordered fallback chain (e.g. v6e1,v5e1)
    #[arg(long, value_parser = |raw: &str| client::parse_tpu_chain(raw).map(AcceleratorChain))]
    tpu: Option<AcceleratorChain>,
    /// Request High-RAM on CPU, T4, or A100
    #[arg(long)]
    high_mem: bool,
    /// Additional attempts per accelerator (default: 1)
    #[arg(long, env = "COLAB_CLI_ASSIGN_RETRIES")]
    retries: Option<u32>,
    /// Maximum seconds to keep polling unavailable pools (0 disables waiting)
    #[arg(long, default_value_t = 0.0, value_parser = parse_timeout_secs, allow_negative_numbers = true)]
    wait: f64,
}

impl HardwareArgs {
    fn allocation_options_set(&self) -> bool {
        self.gpu.is_some()
            || self.tpu.is_some()
            || self.high_mem
            || self.retries.is_some()
            || self.wait > 0.0
    }

    fn targets(&self) -> Vec<AllocationTarget> {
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
enum PadAction {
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
enum DevAction {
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
enum UpdateToggleMode {
    On,
    Off,
    Toggle,
}

impl UpdateToggleMode {
    fn as_option_bool(self) -> Option<bool> {
        match self {
            Self::On => Some(true),
            Self::Off => Some(false),
            Self::Toggle => None,
        }
    }
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
enum UpdateAction {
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
enum SecretAction {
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
enum AuthAction {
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
enum Commands {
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
        /// Google Cloud project ID (falls back to COLAB_QUOTA_PROJECT or `gcloud config get-value project`)
        #[arg(long)]
        project: Option<String>,
        /// Save project ID globally instead of scoping it to the active account
        #[arg(long)]
        global: bool,
        /// Run `gcloud services enable colaboratory.googleapis.com --project <PROJECT>`
        #[arg(long)]
        enable_api: bool,
        /// Print planned actions without writing settings or running gcloud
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnauthorizedRecoveryPlan {
    RetryWithRotatedCreds,
    KeepSessionUnpruned,
    PruneDeadAssignment,
}

fn plan_unauthorized_recovery(
    old_url: &str,
    old_token: &str,
    refreshed: Option<(&str, &str)>,
) -> UnauthorizedRecoveryPlan {
    match refreshed {
        Some((new_url, new_tok)) if new_tok != old_token || new_url != old_url => {
            UnauthorizedRecoveryPlan::RetryWithRotatedCreds
        }
        Some(_) => UnauthorizedRecoveryPlan::KeepSessionUnpruned,
        None => UnauthorizedRecoveryPlan::PruneDeadAssignment,
    }
}

struct AppContext {
    http: Client,
    store: StateStore,
    settings_store: SettingsStore,
    history: HistoryLogger,
    oauth_cfg_path: Option<String>,
    config_override: Option<PathBuf>,
    auth_provider: AuthProvider,
    use_public_api_flag: Option<bool>,
    active_account: ResolvedAccount,
}

impl AppContext {
    fn new(cli: &Cli, use_public_api_flag: Option<bool>) -> Result<Self> {
        let mut http_builder = Client::builder().user_agent("colab-cli");
        if let Some(raw_proxy) = cli
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            http_builder = http_builder.proxy(
                reqwest::Proxy::all(raw_proxy)
                    .with_context(|| format!("Invalid proxy URL '{raw_proxy}'"))?,
            );
        }
        let settings_store = SettingsStore::new()?;
        let active_account = resolve_active_account(&settings_store.load(), cli.user.as_deref())?;
        Ok(Self {
            http: http_builder.build()?,
            store: StateStore::new(cli.config.as_deref())?,
            settings_store,
            history: HistoryLogger::new()?,
            oauth_cfg_path: cli.client_oauth_config.clone(),
            config_override: cli.config.clone(),
            auth_provider: cli.auth,
            use_public_api_flag,
            active_account,
        })
    }

    fn proxy_forward_flags_for_session(&self, s: Option<&SessionState>) -> ssh::ProxyForwardFlags {
        let multi_configured = self.settings_store.load().accounts.len() > 1;
        let user = match s {
            Some(st) => {
                let owner = st.effective_account();
                (multi_configured || owner != DEFAULT_USER_ID).then(|| owner.to_string())
            }
            None => (multi_configured || self.active_account.alias != DEFAULT_USER_ID)
                .then(|| self.active_account.alias.clone()),
        };
        ssh::ProxyForwardFlags {
            oauth_config_path: self.oauth_cfg_path.clone(),
            use_public_api: self.use_public_api_flag,
            user,
        }
    }

    async fn client(&self) -> Result<ColabClient> {
        self.client_for_account(&self.active_account.alias).await
    }

    async fn client_for_account(&self, account: &str) -> Result<ColabClient> {
        let token = get_access_token_for_account(
            &self.http,
            self.oauth_cfg_path.as_deref(),
            self.auth_provider,
            account,
            false,
            Some(&self.settings_store),
        )
        .await?;
        let settings = self.settings_store.load();
        let use_pub = self.use_public_api_flag.unwrap_or(settings.use_public_api);
        Ok(ColabClient::new(
            self.http.clone(),
            token,
            use_pub,
            quota_project_for_account(self.auth_provider, Some(&settings), Some(account)),
        ))
    }

    fn prune_session(&self, name: &str) {
        let _ = self.store.remove(name);
        pad::clear_local_pad_bridge_info(name);
        self.history
            .log_event(name, "session_terminated", json!({ "reason": "pruned" }));
    }

    async fn sync_sessions(
        &self,
    ) -> Result<(HashMap<String, SessionState>, Vec<client::ListedAssignment>)> {
        let target_acc = self.active_account.alias.as_str();
        let initial_local = self.store.list();
        let client = self.client().await?;
        let assignments = client.list_assignments(Some(&self.settings_store)).await?;

        let has_any_for_account = |map: &HashMap<String, SessionState>| {
            map.values()
                .any(|s| s.effective_account().eq_ignore_ascii_case(target_acc))
        };
        if !has_any_for_account(&initial_local) && !has_any_for_account(&self.store.list()) {
            return Ok((HashMap::new(), assignments));
        }

        let remote_by_ep: HashMap<&str, (String, String, chrono::DateTime<Utc>)> = assignments
            .iter()
            .map(|a| {
                (
                    a.endpoint.as_str(),
                    (
                        a.runtime_proxy_info.token.clone(),
                        a.runtime_proxy_info.url.clone(),
                        a.runtime_proxy_info.expires_at(),
                    ),
                )
            })
            .collect();

        let (all_local, pruned_names) = self
            .store
            .reconcile_assignments_for_account(target_acc, &remote_by_ep)?;
        for name in &pruned_names {
            pad::clear_local_pad_bridge_info(name);
            self.history
                .log_event(name, "session_terminated", json!({ "reason": "pruned" }));
        }

        if !pruned_names.is_empty() {
            eprintln!(
                "[colab] Pruned {} stale local session(s).",
                pruned_names.len()
            );
        }
        let account_local = all_local
            .into_iter()
            .filter(|(_, s)| s.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        Ok((account_local, assignments))
    }

    async fn resolve_session_name(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(s) = explicit {
            state::validate_session_name(s)?;
            return Ok(s.to_string());
        }
        let target_acc = self.active_account.alias.as_str();
        let local: HashMap<String, SessionState> = self
            .store
            .list()
            .into_iter()
            .filter(|(_, st)| st.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        if local.is_empty() {
            eprintln!("[colab] Error: No active sessions found. Create one with 'colab new'.");
            std::process::exit(1);
        }
        let (synced, _) = self.sync_sessions().await?;
        let mut names: Vec<String> = synced.keys().cloned().collect();
        names.sort();
        match names.len() {
            0 => {
                eprintln!("[colab] Error: No active sessions found. Create one with 'colab new'.");
                std::process::exit(1);
            }
            1 => {
                eprintln!("[colab] Using unique session '{}'.", names[0]);
                Ok(names.remove(0))
            }
            _ => {
                eprintln!(
                    "[colab] Error: Multiple active sessions found. Specify one with -s: {}",
                    names.join(", ")
                );
                std::process::exit(1);
            }
        }
    }

    async fn resolve_fast_session_name(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(s) = explicit {
            state::validate_session_name(s)?;
            return Ok(s.to_string());
        }
        let target_acc = self.active_account.alias.as_str();
        let local: HashMap<String, SessionState> = self
            .store
            .list()
            .into_iter()
            .filter(|(_, st)| st.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        if local.len() == 1 {
            if let Some((name, st)) = local.into_iter().next() {
                let fresh = st
                    .token_expires_at
                    .map(|exp| exp - Utc::now() > Duration::minutes(5))
                    .unwrap_or(false);
                if fresh {
                    return Ok(name);
                }
            }
        }
        self.resolve_session_name(None).await
    }

    async fn build_pad_transport(
        &self,
        s: &SessionState,
        identity: Option<&str>,
    ) -> Result<pad::PadTransport> {
        let pref = pad::PadTransportPreference::from_env();
        match pref {
            pad::PadTransportPreference::Kernel => Ok(pad::PadTransport::Kernel {
                session_name: s.name.clone(),
                params: pad::PadKernelParams::for_scratchpad(
                    self.http.clone(),
                    &s.name,
                    &s.url,
                    &s.token,
                ),
            }),
            pad::PadTransportPreference::Ssh => {
                which::which("ssh").context(
                    "COLAB_PAD_TRANSPORT=ssh requested, but OpenSSH ('ssh') was not found on PATH",
                )?;
                let _ = ssh::resolve_pubkey(identity).map_err(|code| {
                    anyhow::anyhow!(
                        "COLAB_PAD_TRANSPORT=ssh requested, but SSH public key resolution failed (exit {code})"
                    )
                })?;
                let proxy_cmd = ssh::build_proxy_command_line_ext(
                    &s.name,
                    identity,
                    "cmd",
                    self.auth_provider,
                    self.config_override.as_deref(),
                    &self.proxy_forward_flags_for_session(Some(s)),
                )?;
                Ok(pad::PadTransport::Ssh {
                    session_name: s.name.clone(),
                    proxy_cmd,
                    identity: identity.map(str::to_string),
                })
            }
            pad::PadTransportPreference::Bridge => {
                pad::try_connect_existing_bridge(&self.http, &s.name)
                    .await
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "COLAB_PAD_TRANSPORT=bridge requested, but no healthy loopback mux bridge is active for session '{}'",
                            s.name
                        )
                    })
            }
            pad::PadTransportPreference::Auto => {
                if let Some(bridge) = pad::try_connect_existing_bridge(&self.http, &s.name).await {
                    Ok(bridge)
                } else {
                    Ok(pad::PadTransport::Kernel {
                        session_name: s.name.clone(),
                        params: pad::PadKernelParams::for_scratchpad(
                            self.http.clone(),
                            &s.name,
                            &s.url,
                            &s.token,
                        ),
                    })
                }
            }
        }
    }

    async fn list_fresh_sessions(&self) -> Vec<SessionState> {
        let target_acc = self.active_account.alias.as_str();
        let local: HashMap<String, SessionState> = self
            .store
            .list()
            .into_iter()
            .filter(|(_, s)| s.effective_account().eq_ignore_ascii_case(target_acc))
            .collect();
        if local.is_empty() {
            return Vec::new();
        }
        let any_stale = local.values().any(|s| match s.token_expires_at {
            Some(exp) => exp - Utc::now() <= Duration::minutes(5),
            None => true,
        });
        let map = if any_stale {
            match self.sync_sessions().await {
                Ok((synced, _)) => synced,
                Err(_) => local,
            }
        } else {
            local
        };
        let mut active: Vec<SessionState> = map.into_values().collect();
        active.sort_by(|a, b| a.name.cmp(&b.name));
        active
    }

    fn sync_runtime_kernel_state(&self, name: &str, rt: &ColabRuntime) -> Result<()> {
        let new_kid = rt.kernel_id.clone();
        let new_sid = Some(rt.session_id.clone());
        self.store.update_session(name, |entry| {
            entry.kernel_id = new_kid;
            entry.session_id = new_sid;
        })?;
        Ok(())
    }

    async fn force_refresh_session(&self, name: &str) -> Result<Option<SessionState>> {
        let Some(prev) = self.store.get(name) else {
            return Ok(None);
        };
        let client = self.client_for_account(prev.effective_account()).await?;
        let assignments = client.list_assignments(Some(&self.settings_store)).await?;
        if let Some(found) = assignments.iter().find(|a| a.endpoint == prev.endpoint) {
            let refreshed = self.store.refresh_session_credentials(
                name,
                &found.endpoint,
                found.runtime_proxy_info.token.clone(),
                found.runtime_proxy_info.url.clone(),
                found.runtime_proxy_info.expires_at(),
            )?;
            if let Some(ref fresh) = refreshed {
                pad::update_live_session_creds(name, &prev.url, &fresh.url, &fresh.token);
            }
            Ok(refreshed)
        } else {
            self.prune_session(name);
            Ok(None)
        }
    }

    async fn get_fresh_session(
        &self,
        name: &str,
        ignore_missing: bool,
    ) -> Result<Option<SessionState>> {
        let mut s_opt = self.store.get(name);
        if let Some(ref s) = s_opt {
            let needs_refresh = match s.token_expires_at {
                Some(exp) => exp - Utc::now() <= Duration::minutes(5),
                None => true,
            };
            if needs_refresh {
                s_opt = self.force_refresh_session(name).await?;
            }
        }
        if s_opt.is_none() && !ignore_missing {
            eprintln!("[colab] Session '{name}' not found.");
            std::process::exit(1);
        }
        Ok(s_opt)
    }

    /// On `HTTP 401`, forces a `list_assignments` lookup before pruning the session.
    /// - `Ok(Some(fresh))` => proxy token rotated while VM is alive; caller can retry once.
    /// - `Ok(None)` => runtime confirmed gone and pruned; caller should exit 1.
    /// - `Err(())` => non-terminal error or live assignment with unchanged creds; keep session.
    async fn recover_401_or_prune_terminal(
        &self,
        s: &SessionState,
        err: &anyhow::Error,
    ) -> std::result::Result<Option<SessionState>, ()> {
        if is_unauthorized_error(err) {
            match self.force_refresh_session(&s.name).await {
                Ok(fresh_opt) => {
                    let pair = fresh_opt
                        .as_ref()
                        .map(|f| (f.url.as_str(), f.token.as_str()));
                    match plan_unauthorized_recovery(&s.url, &s.token, pair) {
                        UnauthorizedRecoveryPlan::RetryWithRotatedCreds => Ok(fresh_opt),
                        UnauthorizedRecoveryPlan::KeepSessionUnpruned => Err(()),
                        UnauthorizedRecoveryPlan::PruneDeadAssignment => Ok(None),
                    }
                }
                Err(_) => Err(()),
            }
        } else if is_terminal_error(err) {
            self.prune_session(&s.name);
            Ok(None)
        } else {
            Err(())
        }
    }

    async fn require_fresh_session(&self, name: &str) -> Result<SessionState> {
        match self.get_fresh_session(name, false).await? {
            Some(s) => Ok(s),
            None => anyhow::bail!("Session '{name}' not found."),
        }
    }

    async fn create_session(
        &self,
        name: String,
        hardware: &HardwareArgs,
        via: Option<&str>,
    ) -> Result<SessionState> {
        state::validate_session_name(&name)?;
        let targets = hardware.targets();
        if hardware.high_mem {
            for target in targets
                .iter()
                .filter(|target| !target.accelerator.supports_high_mem())
            {
                eprintln!(
                    "[colab] --high-mem ignored for {}: this accelerator offers one machine shape.",
                    target.accelerator.as_str()
                );
            }
        }

        eprintln!("[colab] Creating session '{name}'...");
        let client = self.client().await?;
        let policy = AssignPolicy {
            retries: hardware.retries.unwrap_or(1),
            wait: std::time::Duration::try_from_secs_f64(hardware.wait)?,
        };
        let (
            (endpoint, rpi),
            AllocationTarget {
                variant,
                accelerator,
                shape,
            },
        ) = client.assign(&targets, policy).await?;

        let account_tag = (self.active_account.alias != DEFAULT_USER_ID)
            .then(|| self.active_account.alias.clone());
        let s = SessionState {
            name: name.clone(),
            token: rpi.token.clone(),
            url: rpi.url.clone(),
            endpoint: endpoint.clone(),
            token_expires_at: Some(rpi.expires_at()),
            variant: variant.as_str().to_string(),
            accelerator: accelerator.as_str().to_string(),
            machine_shape: shape.name().to_string(),
            kernel_id: None,
            session_id: None,
            last_execution: None,
            running: None,
            account: account_tag,
        };

        self.store.add(&s)?;
        pad::clear_local_pad_bridge_info(&name);
        let mut ev = json!({
            "endpoint": endpoint,
            "variant": s.variant,
            "accelerator": s.accelerator,
            "machine_shape": s.machine_shape,
            "account": s.effective_account(),
        });
        if let Some(v) = via {
            ev["via"] = Value::String(v.to_string());
        }
        self.history.log_event(&name, "session_created", ev);
        Ok(s)
    }

    async fn stop_one(&self, name: &str, s: &SessionState, reason: &str) -> Result<()> {
        eprintln!("[colab] Stopping session '{name}'...");
        if s.kernel_id.is_some() {
            let rt = ColabRuntime::new(
                self.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );
            let _ = rt.shutdown_kernel().await;
        }
        if let Some((pad_kid, pad_sid)) = pad::load_persisted_pad_kernel_ids(name, &s.url) {
            if Some(pad_kid.as_str()) != s.kernel_id.as_deref() {
                let pad_rt =
                    ColabRuntime::new(self.http.clone(), &s.url, &s.token, Some(pad_kid), pad_sid);
                let _ = pad_rt.shutdown_kernel().await;
            }
        }
        let client = self.client_for_account(s.effective_account()).await?;
        client.unassign(&s.endpoint).await?;
        self.store.remove(name)?;
        pad::clear_local_pad_bridge_info(name);
        self.history
            .log_event(name, "session_terminated", json!({ "reason": reason }));
        Ok(())
    }

    async fn execute_logout(&self, target_query: Option<&str>, all: bool) -> Result<()> {
        if self.auth_provider == AuthProvider::Adc {
            println!(
                "[colab] Using --auth=adc. Run 'gcloud auth application-default revoke' to sign out."
            );
            return Ok(());
        }
        let settings = self.settings_store.load();
        if all {
            let mut targets: BTreeSet<String> = settings.accounts.keys().cloned().collect();
            targets.insert(DEFAULT_USER_ID.to_string());
            let mut removed_any = false;
            for acc in &targets {
                if clear_oauth_token_for_account(acc)? {
                    removed_any = true;
                }
            }
            let _ = self.settings_store.update(|st| {
                st.public_api_supported = None;
                st.tunnel_api_supported = None;
                st.preferred_user = None;
                st.last_user = None;
                for meta in st.accounts.values_mut() {
                    meta.public_api_supported = None;
                    meta.tunnel_api_supported = None;
                }
                Ok(())
            });
            let active_count = self.store.clear_all_proxy_tokens().unwrap_or(0);
            println!(
                "{}",
                if removed_any {
                    "[colab] Logged out of all accounts."
                } else {
                    "[colab] Already logged out."
                }
            );
            if active_count > 0 {
                eprintln!(
                    "[colab] Warning: {active_count} local session(s) may still be running remotely."
                );
            }
            return Ok(());
        }

        let target_acc = match target_query {
            Some(q) => resolve_account_identifier(&settings, q)?,
            None => self.active_account.alias.clone(),
        };
        let removed = clear_oauth_token_for_account(&target_acc)?;
        println!(
            "{}",
            if removed {
                if target_acc == DEFAULT_USER_ID && settings.accounts.len() <= 1 {
                    "[colab] Logged out.".to_string()
                } else {
                    format!("[colab] Logged out account '{target_acc}'.")
                }
            } else {
                "[colab] Already logged out.".to_string()
            }
        );
        let fallback_next = settings
            .accounts
            .keys()
            .find(|k| *k != &target_acc && has_keyring_token_for_account(k))
            .cloned()
            .or_else(|| {
                (target_acc != DEFAULT_USER_ID && has_keyring_token_for_account(DEFAULT_USER_ID))
                    .then(|| DEFAULT_USER_ID.to_string())
            });
        let target_copy = target_acc.clone();
        let _ = self.settings_store.update(|st| {
            if target_copy == DEFAULT_USER_ID {
                st.public_api_supported = None;
                st.tunnel_api_supported = None;
            }
            if let Some(meta) = st.accounts.get_mut(&target_copy) {
                meta.public_api_supported = None;
                meta.tunnel_api_supported = None;
            }
            if st.preferred_user.as_deref() == Some(target_copy.as_str()) {
                st.preferred_user = None;
            }
            if st.last_user.as_deref() == Some(target_copy.as_str()) {
                st.last_user = fallback_next;
            }
            Ok(())
        });

        let active_count = self
            .store
            .clear_proxy_tokens_for_account(&target_acc)
            .unwrap_or(0);
        if active_count > 0 {
            eprintln!(
                "[colab] Warning: {active_count} local session(s) may still be running on account '{target_acc}'."
            );
        }
        Ok(())
    }

    fn execute_secret_action(&self, action: SecretAction, top_json: bool) -> Result<()> {
        match action {
            SecretAction::Set {
                key,
                value,
                stdin,
                global,
            } => {
                state::validate_secret_key(&key)?;
                let secret_val = match value {
                    Some(v) => {
                        anyhow::ensure!(!stdin, "Pass either `<VALUE>` or `--stdin`, not both.");
                        v
                    }
                    None if stdin || !io::stdin().is_terminal() => {
                        let mut buf = String::new();
                        io::stdin().read_to_string(&mut buf)?;
                        buf.trim_end_matches(['\r', '\n']).to_string()
                    }
                    None => {
                        eprint!("Enter secret value for {key}: ");
                        io::stderr().flush()?;
                        let mut line = String::new();
                        io::stdin().read_line(&mut line)?;
                        line.trim_end_matches(['\r', '\n']).to_string()
                    }
                };
                let scope = (!global).then_some(self.active_account.alias.as_str());
                set_secret_value(&self.settings_store, scope, &key, &secret_val)?;
                println!(
                    "[colab] Stored secret '{key}' in OS keyring (scope: {}). Available via `os.environ[{key:?}]` and `google.colab.userdata.get({key:?})`.",
                    match scope {
                        Some(acc) => format!("user:{acc}"),
                        None => "global".to_string(),
                    }
                );
            }
            SecretAction::List {
                global,
                json: sub_json,
            } => {
                let settings = self.settings_store.load();
                let entries = if global {
                    list_global_secrets(&settings)
                } else {
                    list_secrets_for_account(&settings, &self.active_account.alias)
                };
                if top_json || sub_json {
                    println!("{}", serde_json::to_string_pretty(&entries)?);
                } else if entries.is_empty() {
                    if global {
                        println!(
                            "[colab] No global secrets configured. Add one with `colab secret set <KEY> --global`."
                        );
                    } else {
                        println!(
                            "[colab] No secrets configured for account '{}'. Add one with `colab secret set <KEY>`.",
                            self.active_account.alias
                        );
                    }
                } else {
                    if global {
                        println!("[colab] Global Secrets (shared fallback across all accounts):");
                    } else {
                        println!(
                            "[colab] Effective Secrets for '{}' (auto-injected into exec/run/repl):",
                            self.active_account.alias
                        );
                    }
                    for e in &entries {
                        let note = if e.overrides_global {
                            " (overrides global)"
                        } else {
                            ""
                        };
                        let kr = if e.stored_in_keyring {
                            "keyring:ok"
                        } else {
                            "keyring:missing"
                        };
                        println!("  {:24} | {:14} | {kr}{note}", e.key, e.scope);
                    }
                }
            }
            SecretAction::Get {
                key,
                reveal,
                global,
            } => {
                state::validate_secret_key(&key)?;
                let acc = self.active_account.alias.as_str();
                let (scope, val_opt) = if global {
                    ("global".to_string(), get_secret_from_keyring(None, &key))
                } else if let Some(v) = get_secret_from_keyring(Some(acc), &key) {
                    (format!("user:{acc}"), Some(v))
                } else if let Some(v) = get_secret_from_keyring(None, &key) {
                    ("global".to_string(), Some(v))
                } else {
                    ("none".to_string(), None)
                };
                let Some(val) = val_opt else {
                    if global {
                        anyhow::bail!("Secret '{key}' not found in global scope.");
                    } else {
                        anyhow::bail!(
                            "Secret '{key}' not found in account '{acc}' or global scope."
                        );
                    }
                };
                if reveal {
                    println!("{val}");
                } else {
                    println!(
                        "{key}: <hidden, {} bytes, scope={scope}> (pass --reveal to print value)",
                        val.len()
                    );
                }
            }
            SecretAction::Rm { key, global } => {
                let scope = (!global).then_some(self.active_account.alias.as_str());
                let removed = remove_secret_value(&self.settings_store, scope, &key)?;
                if removed {
                    println!(
                        "[colab] Removed secret '{key}' from {} scope.",
                        match scope {
                            Some(acc) => format!("user:{acc}"),
                            None => "global".to_string(),
                        }
                    );
                } else {
                    println!("[colab] Secret '{key}' was not present.");
                }
            }
        }
        Ok(())
    }

    async fn print_whoami_or_status(&self, want_json: bool) -> Result<()> {
        let account = self.active_account.alias.as_str();
        let token = get_access_token_for_account(
            &self.http,
            self.oauth_cfg_path.as_deref(),
            self.auth_provider,
            account,
            true,
            Some(&self.settings_store),
        )
        .await?;
        let info = fetch_tokeninfo(&self.http, &token).await?;
        let settings = self.settings_store.load();
        let qp = quota_project_for_account(self.auth_provider, Some(&settings), Some(account));

        if let Some(ref em) = info.email {
            if self.auth_provider == AuthProvider::Oauth2 {
                let em_copy = em.clone();
                let acc_copy = account.to_string();
                let _ = self.settings_store.update(|st| {
                    if st.accounts.contains_key(&acc_copy) || acc_copy != DEFAULT_USER_ID {
                        st.accounts.entry(acc_copy).or_default().email = Some(em_copy);
                    }
                    Ok(())
                });
            }
        }

        if want_json {
            let doc = json!({
                "account": account,
                "resolution_source": self.active_account.source.as_str(),
                "auth_provider": self.auth_provider.as_str(),
                "email": info.email,
                "audience": info.audience,
                "expires_in_secs": info.expires_in_secs,
                "quota_project": qp,
                "preferred_user": settings.preferred_user,
                "last_user": settings.last_user,
                "scopes": info.scopes,
            });
            println!("{}", serde_json::to_string_pretty(&doc)?);
            return Ok(());
        }

        let email = info
            .email
            .as_deref()
            .unwrap_or("<unavailable: token has no userinfo.email scope>");
        let aud = info.audience.as_deref().unwrap_or("<none>");
        let exp_str = info
            .expires_in_secs
            .map(|secs| format!("{}m", secs / 60))
            .unwrap_or_else(|| "<unknown>".to_string());

        println!(
            "Account:       {} (via {})",
            account,
            self.active_account.source.as_str()
        );
        println!("Auth provider: {}", self.auth_provider.as_str());
        println!("Email:         {email}");
        if let Some(proj) = qp {
            println!("Quota project: {proj}");
        }
        println!("Audience:      {aud}");
        println!("Expires in:    {exp_str}");
        if info.scopes.is_empty() {
            println!("Scopes:        <none>");
        } else {
            println!("Scopes:");
            for sc in &info.scopes {
                println!("  - {sc}");
            }
        }
        Ok(())
    }

    async fn run_vm_auth(&self, session: Option<&str>) -> Result<()> {
        let name = self.resolve_session_name(session).await?;
        let s = self.require_fresh_session(&name).await?;
        let code = VM_AUTH_PY;
        println!("[colab] Starting Google Auth flow on {name}...");
        let mut rt = ColabRuntime::new(
            self.http.clone(),
            &s.url,
            &s.token,
            s.kernel_id.clone(),
            s.session_id.clone(),
        );
        let mut hook = |out: &Value| render_output_item(out, None, false);
        let auth_res = rt
            .execute_code(code, true, Some(600.0), Some(&mut hook), None)
            .await;
        self.sync_runtime_kernel_state(&name, &rt)?;
        let outputs = auth_res?;
        self.history.log_event(
            &name,
            "automation_result",
            json!({ "op": "auth", "outputs": outputs }),
        );
        exit_on_kernel_error(&outputs);
        Ok(())
    }
}

fn format_session_line(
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

fn parse_timeout_secs(raw: &str) -> std::result::Result<f64, String> {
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

fn build_drivemount_plan(path: &str, force_remount: bool, timeout_secs: f64) -> (String, f64) {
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
    let code = if force_remount {
        format!(
            "from google.colab import drive\ndrive.mount({path:?}, force_remount=True, timeout_ms={timeout_ms})"
        )
    } else {
        format!("from google.colab import drive\ndrive.mount({path:?}, timeout_ms={timeout_ms})")
    };
    (code, outer_ws_timeout_secs)
}

fn normalize_colab_host(raw: &str) -> std::result::Result<String, String> {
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

fn history_export_extension(path: &Path) -> Result<String> {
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

fn parse_env_vars(raw_envs: &[String]) -> Vec<(String, String)> {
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

fn exit_on_kernel_error(outputs: &[Value]) {
    let code = exit_code_from_outputs(outputs);
    if code != 0 {
        std::process::exit(code);
    }
}

struct SessionRunningGuard<'a> {
    store: &'a StateStore,
    session_name: String,
}

impl<'a> SessionRunningGuard<'a> {
    fn new(store: &'a StateStore, session_name: &str) -> Self {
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

fn join_remote_shell_argv(words: &[String]) -> String {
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

fn join_powershell_argv(words: &[String]) -> String {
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

fn split_editor_command(raw: &str) -> Result<(String, Vec<String>)> {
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

fn strip_bom(s: &str) -> &str {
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

const EXEC_PREFLIGHT_PY: &str = "import os, warnings; warnings.filterwarnings('ignore', message='To exit: use'); os.makedirs('/content', exist_ok=True); os.chdir('/content')";
const REPL_PREFLIGHT_PY: &str =
    "import os; os.makedirs('/content', exist_ok=True); os.chdir('/content')";
const VM_AUTH_PY: &str =
    "import os\nos.environ['USE_AUTH_EPHEM'] = '0'\nfrom google.colab import auth\nauth.authenticate_user()";

fn escape_py_json_string_literal(raw_json: &str) -> String {
    serde_json::to_string(raw_json)
        .expect("JSON string literal serializes")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn build_silent_runtime_setup_py(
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

fn build_run_base_setup_py(argv: &[String]) -> String {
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

fn build_install_packages_py(cmd_items: &[String]) -> String {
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
fn build_env_prelude(envs: &[(String, String)]) -> String {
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

fn export_history(events: &[Value], session_name: &str, output_path: &Path) -> Result<()> {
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

fn resolve_use_public_api(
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

fn main() -> Result<()> {
    let handle = std::thread::Builder::new()
        .name("colab-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(real_main)
        .context("failed to spawn colab main thread")?;
    match handle.join() {
        Ok(res) => res,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn real_main() -> Result<()> {
    let mut cli = Cli::parse();
    if cli.public_api && cli.no_public_api {
        eprintln!("error: --public-api cannot be used with --no-public-api");
        std::process::exit(2);
    }
    let Some(command) = cli.command.take() else {
        let help = Cli::command().render_help().to_string();
        print!("{help}");
        if !help.ends_with('\n') {
            println!();
        }
        return Ok(());
    };
    let use_public_api = (cli.public_api || cli.no_public_api).then_some(cli.public_api);
    let use_public_api =
        resolve_use_public_api(use_public_api, || std::env::var("COLAB_CLI_PUBLIC_API"))?;

    match &command {
        Commands::Version => {
            println!("Version: {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Commands::Readme => {
            print!("{BUNDLED_README}");
            return Ok(());
        }
        Commands::Skill => {
            print!("{BUNDLED_SKILL}");
            return Ok(());
        }
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(*shell, &mut cmd, "colab", &mut io::stdout());
            return Ok(());
        }
        Commands::Pay => {
            let url = "https://colab.research.google.com/signup";
            println!("[colab] Opening {url}...");
            let _ = open::that(url);
            return Ok(());
        }
        _ => {}
    }

    if cli.logtostderr {
        tracing_subscriber::fmt()
            .with_env_filter("debug")
            .with_writer(io::stderr)
            .init();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(Box::pin(run_async(cli, command, use_public_api)))
}

fn should_run_background_update_hook(cmd: &Commands) -> bool {
    match cmd {
        Commands::Version
        | Commands::Pay
        | Commands::Readme
        | Commands::Skill
        | Commands::Completions { .. }
        | Commands::Update { .. } => false,
        Commands::Specs { json: true }
        | Commands::Usage { json: true }
        | Commands::Attach { json: true, .. }
        | Commands::Whoami { json: true }
        | Commands::TestPublicApi { json: true } => false,
        Commands::Secret { json, action } => {
            if *json {
                return false;
            }
            !matches!(
                action,
                SecretAction::List { json: true, .. } | SecretAction::Get { .. }
            )
        }
        Commands::Auth { json, action, .. } => {
            if *json {
                return false;
            }
            !matches!(
                action,
                Some(
                    AuthAction::Status { json: true }
                        | AuthAction::List { json: true }
                        | AuthAction::Token
                        | AuthAction::Secret {
                            action: SecretAction::List { json: true, .. }
                                | SecretAction::Get { .. }
                        }
                )
            )
        }
        Commands::Ssh {
            proxy_mode, cmd, ..
        } => !*proxy_mode && cmd.is_empty(),
        Commands::Dev { json, action, .. } => {
            if *json {
                return false;
            }
            !matches!(
                action,
                Some(
                    DevAction::Status { json: true, .. }
                        | DevAction::Exec { json: true, .. }
                        | DevAction::Win { json: true, .. }
                )
            )
        }
        _ => true,
    }
}

async fn run_async(cli: Cli, command: Commands, use_public_api: Option<bool>) -> Result<()> {
    let ctx = AppContext::new(&cli, use_public_api)?;

    if should_run_background_update_hook(&command) {
        update::maybe_run_background_update(&ctx.settings_store).await;
    }

    match command {
        Commands::Version
        | Commands::Pay
        | Commands::Readme
        | Commands::Skill
        | Commands::Completions { .. } => {
            unreachable!("handled in main")
        }

        Commands::Update {
            check,
            force,
            target,
            winget,
            json: top_json,
            action,
        } => {
            update::cleanup_stale_old_binaries(&ctx.settings_store);

            if winget && (check || force || target.is_some() || action.is_some()) {
                anyhow::bail!(
                    "--winget cannot be combined with --check, --force, --target, or update subcommands."
                );
            }
            if action.is_some() && (check || force) {
                anyhow::bail!(
                    "--check and --force cannot be combined with 'colab update <status|auto|check>' subcommands."
                );
            }
            if target.is_some()
                && matches!(
                    action,
                    Some(
                        UpdateAction::Status { .. }
                            | UpdateAction::Auto { .. }
                            | UpdateAction::Check { mode: Some(_), .. }
                    )
                )
            {
                anyhow::bail!(
                    "--target can only be used with 'colab update' or 'colab update check'."
                );
            }

            if winget {
                let code = update::run_winget_upgrade()?;
                if top_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "method": "winget",
                            "package_id": update::WINGET_PACKAGE_ID,
                            "exit_code": code,
                            "ok": code == 0,
                        }))?
                    );
                }
                if code != 0 {
                    if !top_json {
                        eprintln!(
                            "[colab] Tip: Run 'colab update' (without --winget) to install the latest SHA-256 verified release directly from GitHub Releases without waiting for WinGet catalog sync."
                        );
                    }
                    std::process::exit(code);
                }
                return Ok(());
            }

            match action {
                Some(UpdateAction::Status { json: sub_json }) => {
                    let snap = update::snapshot_status(&ctx.settings_store);
                    if top_json || sub_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&update::serialize_status_json(&snap))?
                        );
                    } else {
                        println!("{}", update::format_status_human(&snap));
                    }
                    return Ok(());
                }
                Some(UpdateAction::Auto {
                    mode,
                    json: sub_json,
                }) => {
                    let want_json = top_json || sub_json;
                    if let Some(m) = mode {
                        let (_, enabled) =
                            update::set_auto_update(&ctx.settings_store, m.as_option_bool())?;
                        if !want_json {
                            println!(
                                "[colab] Persistent automatic updates -> '{}' (saved to {}).",
                                if enabled { "on" } else { "off" },
                                ctx.settings_store.path().display()
                            );
                        }
                    }
                    let snap = update::snapshot_status(&ctx.settings_store);
                    if want_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&update::serialize_status_json(&snap))?
                        );
                    } else if mode.is_none() {
                        println!("{}", update::format_status_human(&snap));
                    }
                    return Ok(());
                }
                Some(UpdateAction::Check {
                    mode: Some(m),
                    json: sub_json,
                }) => {
                    let want_json = top_json || sub_json;
                    let (_, enabled) =
                        update::set_update_check(&ctx.settings_store, m.as_option_bool())?;
                    if want_json {
                        let snap = update::snapshot_status(&ctx.settings_store);
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&update::serialize_status_json(&snap))?
                        );
                    } else {
                        println!(
                            "[colab] Periodic background update checks -> '{}' (saved to {}).",
                            if enabled { "on" } else { "off" },
                            ctx.settings_store.path().display()
                        );
                    }
                    return Ok(());
                }
                Some(UpdateAction::Check {
                    mode: None,
                    json: sub_json,
                }) => {
                    let want_json = top_json || sub_json;
                    let outcome = update::perform_update(
                        &ctx.http,
                        &ctx.settings_store,
                        &update::UpdateOptions {
                            check_only: true,
                            force: false,
                            target_tag: target,
                            ..Default::default()
                        },
                    )
                    .await?;
                    if want_json {
                        println!("{}", serde_json::to_string_pretty(&outcome)?);
                    } else {
                        println!("{}", update::format_outcome_human(&outcome));
                    }
                    return Ok(());
                }
                None => {}
            }

            let outcome = update::perform_update(
                &ctx.http,
                &ctx.settings_store,
                &update::UpdateOptions {
                    check_only: check,
                    force,
                    target_tag: target,
                    ..Default::default()
                },
            )
            .await?;
            if top_json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!("{}", update::format_outcome_human(&outcome));
            }
        }

        Commands::Logout { account, all } => {
            ctx.execute_logout(account.as_deref(), all).await?;
        }

        Commands::Whoami { json } => {
            ctx.print_whoami_or_status(json).await?;
        }

        Commands::Secret { json, action } => {
            ctx.execute_secret_action(action, json)?;
        }

        Commands::TestPublicApi { json } => {
            let client = ctx.client().await?;
            let (pub_ok, tun_ok) = client
                .check_api_access_for_account(&ctx.settings_store, Some(&ctx.active_account.alias))
                .await;
            if json {
                let doc = json!({
                    "account": ctx.active_account.alias,
                    "auth_provider": ctx.auth_provider.as_str(),
                    "public_api": {
                        "host": "colaboratory.googleapis.com",
                        "ok": pub_ok,
                    },
                    "tunnel_api": {
                        "host": "colab.research.google.com",
                        "ok": tun_ok,
                    },
                });
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                println!(
                    "Public API (colaboratory.googleapis.com): {}",
                    if pub_ok { "OK" } else { "FAILED" }
                );
                println!(
                    "Tunnel API (colab.research.google.com):   {}",
                    if tun_ok { "OK" } else { "FAILED" }
                );
            }
        }

        Commands::InitGcpProjectForPublicApi {
            project,
            global,
            enable_api,
            dry_run,
        } => {
            let resolved_proj = match project
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    std::env::var("COLAB_QUOTA_PROJECT")
                        .ok()
                        .or_else(|| std::env::var("GOOGLE_CLOUD_QUOTA_PROJECT").ok())
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                }) {
                Some(p) => p,
                None => {
                    let out = Command::new("gcloud")
                        .args(["config", "get-value", "project", "--quiet"])
                        .output()
                        .context(
                            "Pass `--project <GCP_PROJECT_ID>` (or install `gcloud` with an active default project)",
                        )?;
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    anyhow::ensure!(
                        out.status.success() && !stdout.is_empty() && stdout != "(unset)",
                        "No active GCP project found in gcloud config; pass `--project <GCP_PROJECT_ID>` explicitly."
                    );
                    stdout
                }
            };
            anyhow::ensure!(
                resolved_proj.len() <= 64
                    && resolved_proj
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '.')),
                "Invalid GCP project ID '{resolved_proj}'"
            );

            let acc = ctx.active_account.alias.clone();
            if dry_run {
                println!(
                    "[colab] Dry run: would configure quota_project='{resolved_proj}' ({}) and enable use_public_api.",
                    if global {
                        "global".to_string()
                    } else {
                        format!("account '{acc}'")
                    }
                );
                println!(
                    "[colab] GCP API enablement command: gcloud services enable colaboratory.googleapis.com --project {resolved_proj}"
                );
                return Ok(());
            }

            if enable_api {
                println!(
                    "[colab] Enabling colaboratory.googleapis.com on project '{resolved_proj}' via gcloud..."
                );
                let status = Command::new("gcloud")
                    .args([
                        "services",
                        "enable",
                        "colaboratory.googleapis.com",
                        "--project",
                        &resolved_proj,
                    ])
                    .status()
                    .context("Failed executing `gcloud services enable`")?;
                anyhow::ensure!(
                    status.success(),
                    "`gcloud services enable colaboratory.googleapis.com` exited with {status}"
                );
            }

            ctx.settings_store.update(|st| {
                st.use_public_api = true;
                if global {
                    st.quota_project = Some(resolved_proj.clone());
                } else {
                    st.accounts.entry(acc.clone()).or_default().quota_project =
                        Some(resolved_proj.clone());
                }
                Ok(())
            })?;

            println!(
                "[colab] Saved quota project '{resolved_proj}' ({}) and enabled Public API mode.",
                if global {
                    "global".to_string()
                } else {
                    format!("account '{acc}'")
                }
            );
            if !enable_api {
                println!(
                    "  Tip: ensure the API is enabled with: gcloud services enable colaboratory.googleapis.com --project {resolved_proj}"
                );
            }
            if let Ok(client) = ctx.client().await {
                let (pub_ok, _) = client
                    .check_api_access_for_account(&ctx.settings_store, Some(&acc))
                    .await;
                println!(
                    "  Public API probe (colaboratory.googleapis.com): {}",
                    if pub_ok {
                        "OK"
                    } else {
                        "FAILED (verify `colaboratory.googleapis.com` is enabled and IAM role `serviceusage.services.use` is granted)"
                    }
                );
            }
        }

        Commands::Specs { json: want_json } => {
            let report = match ctx.client().await {
                Ok(client) => client.get_runtime_specs(Some(&ctx.settings_store)).await,
                Err(_) => client::RuntimeSpecsReport {
                    source: "builtin_catalog".to_string(),
                    specs: client::builtin_runtime_specs(),
                },
            };
            if want_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "[colab] Available Runtime Specifications (source: {}):",
                    report.source
                );
                for sp in &report.specs {
                    println!(
                        "  {:7} | {:16} | Shapes: {}",
                        sp.variant,
                        hardware_label(&sp.accelerator),
                        sp.shapes.join(", ")
                    );
                }
            }
        }

        Commands::Usage { json: want_json } => {
            let client = ctx.client().await?;
            let report = client.get_usage_report(Some(&ctx.settings_store)).await?;
            if want_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", format_usage_report(&report));
            }
        }

        Commands::New { session, hardware } => {
            let name =
                session.unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..6].to_string());
            state::validate_session_name(&name)?;
            if ctx.get_fresh_session(&name, true).await?.is_some() {
                anyhow::bail!(
                    "Session '{name}' already exists and is active. Stop it first with 'colab stop -s {name}' or choose a different session name."
                );
            }
            ctx.create_session(name, &hardware, None).await?;
            println!("[colab] Session READY.");
        }

        Commands::Attach {
            endpoint,
            session,
            json: want_json,
        } => {
            if let Some(ref sname) = session {
                state::validate_session_name(sname)?;
            }
            let (local_acc, assignments) = ctx.sync_sessions().await?;
            if assignments.is_empty() {
                anyhow::bail!(
                    "No active remote Colab runtimes found on account '{}'.",
                    ctx.active_account.alias
                );
            }

            let target = match endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(q) => match client::resolve_untracked_assignment_query(&assignments, q) {
                    Ok(Some(found)) => found.clone(),
                    Ok(None) => anyhow::bail!(
                        "No active remote runtime matching '{q}' found on account '{}'.",
                        ctx.active_account.alias
                    ),
                    Err(ambiguous) => anyhow::bail!(
                        "Ambiguous runtime prefix '{q}'; matches: {}",
                        ambiguous.join(", ")
                    ),
                },
                None => {
                    let untracked = client::filter_untracked_assignments(
                        &assignments,
                        local_acc.values().map(|s| s.endpoint.as_str()),
                    );
                    match untracked.len() {
                        1 => untracked[0].clone(),
                        0 if assignments.len() == 1 => assignments[0].clone(),
                        0 => anyhow::bail!(
                            "All {} active remote runtime(s) are already tracked locally. Pass an endpoint ID or prefix to re-bind.",
                            assignments.len()
                        ),
                        _ => {
                            let eps: Vec<&str> =
                                untracked.iter().map(|a| a.endpoint.as_str()).collect();
                            anyhow::bail!(
                                "Multiple untracked remote runtimes active; specify one explicitly: {}",
                                eps.join(", ")
                            );
                        }
                    }
                }
            };

            let all_local = ctx.store.list();
            let chosen_name = match session {
                Some(explicit) => {
                    if let Some(existing) = all_local.get(&explicit) {
                        if existing.endpoint != target.endpoint {
                            anyhow::bail!(
                                "Local session name '{explicit}' is already bound to endpoint '{}'. Choose another name with `-s`.",
                                existing.endpoint
                            );
                        }
                    }
                    explicit
                }
                None => {
                    if let Some((existing_name, _)) = all_local
                        .iter()
                        .find(|(_, st)| st.endpoint == target.endpoint)
                    {
                        existing_name.clone()
                    } else {
                        let tail: String = target
                            .endpoint
                            .chars()
                            .rev()
                            .filter(|c| c.is_ascii_alphanumeric())
                            .take(6)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        let base = if tail.is_empty() {
                            format!("att-{}", &Uuid::new_v4().simple().to_string()[..6])
                        } else {
                            format!("att-{}", tail.to_ascii_lowercase())
                        };
                        if !all_local.contains_key(&base) {
                            base
                        } else {
                            format!("{base}-{}", &Uuid::new_v4().simple().to_string()[..4])
                        }
                    }
                }
            };

            let probe_rt = ColabRuntime::new(
                ctx.http.clone(),
                &target.runtime_proxy_info.url,
                &target.runtime_proxy_info.token,
                None,
                None,
            );
            let discovered_kernels = probe_rt.list_kernels().await.unwrap_or_default();
            let bound_kernel = select_attachable_kernel(&discovered_kernels).cloned();

            let account_tag = (ctx.active_account.alias != DEFAULT_USER_ID)
                .then(|| ctx.active_account.alias.clone());
            let prev = all_local.get(&chosen_name);
            let s = SessionState {
                name: chosen_name.clone(),
                token: target.runtime_proxy_info.token.clone(),
                url: target.runtime_proxy_info.url.clone(),
                endpoint: target.endpoint.clone(),
                token_expires_at: Some(target.runtime_proxy_info.expires_at()),
                variant: target.variant_name.clone(),
                accelerator: target.accelerator.clone(),
                machine_shape: target.machine_shape_name.clone(),
                kernel_id: bound_kernel
                    .as_ref()
                    .map(|k| k.id.clone())
                    .or_else(|| prev.and_then(|p| p.kernel_id.clone())),
                session_id: prev.and_then(|p| p.session_id.clone()),
                last_execution: prev.and_then(|p| p.last_execution.clone()),
                running: None,
                account: account_tag,
            };

            ctx.store.add(&s)?;
            ctx.history.log_event(
                &chosen_name,
                "session_attached",
                json!({
                    "endpoint": s.endpoint,
                    "accelerator": s.accelerator,
                    "variant": s.variant,
                    "machine_shape": s.machine_shape,
                    "kernel_id": s.kernel_id,
                    "account": s.effective_account(),
                }),
            );

            if want_json {
                let doc = json!({
                    "session": s.name,
                    "account": s.effective_account(),
                    "endpoint": s.endpoint,
                    "accelerator": s.accelerator,
                    "variant": s.variant,
                    "machine_shape": s.machine_shape,
                    "kernel_id": s.kernel_id,
                    "discovered_kernels": discovered_kernels.len(),
                });
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                println!(
                    "[colab] Attached session '{}' -> {} ({}, {}) | Kernel: {}",
                    s.name,
                    s.endpoint,
                    hardware_label(&s.accelerator),
                    shape_display_label(&s.machine_shape),
                    s.kernel_id
                        .as_deref()
                        .unwrap_or("none (will allocate on next exec)")
                );
            }
        }

        Commands::Pad {
            session,
            identity,
            action,
        } => {
            let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let name = ctx.resolve_fast_session_name(session.as_deref()).await?;
            let Some(s) = ctx.get_fresh_session(&name, false).await? else {
                eprintln!("[colab] Session '{name}' not found.");
                std::process::exit(1);
            };

            let transport = ctx.build_pad_transport(&s, identity.as_deref()).await?;

            let repl_cmd = match action.unwrap_or(PadAction::Status) {
                PadAction::Status => pad::PadReplCommand::Status,
                PadAction::Use { specs } => pad::PadReplCommand::Use(
                    specs
                        .iter()
                        .map(|sp| pad::ToolchainSpec::parse(sp))
                        .collect::<Result<Vec<_>>>()?,
                ),
                PadAction::Add { packages } => pad::PadReplCommand::Add(
                    packages
                        .iter()
                        .map(|pk| pad::PadPackageSpec::parse(pk))
                        .collect::<Result<Vec<_>>>()?,
                ),
                PadAction::Clone { repo, dir } => pad::PadReplCommand::Clone {
                    spec: pad::PadPackageSpec::parse_gh_clone(&repo, dir.as_deref())?,
                },
                PadAction::Init { template, name } => {
                    let clean_name = match name {
                        Some(n) => {
                            let s = pad::validate_safe_rel_path(&n)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        None => None,
                    };
                    pad::PadReplCommand::Init {
                        template: pad::PadTemplate::parse(&template)?,
                        name: clean_name,
                    }
                }
                PadAction::Run {
                    windows_target,
                    auto_pull,
                    command,
                } => pad::PadReplCommand::Run {
                    command: join_remote_shell_argv(&command),
                    windows_target,
                    auto_pull,
                },
                PadAction::Push { local, remote } => {
                    let clean_rem = match remote {
                        Some(r) => {
                            let s = pad::validate_safe_rel_path(&r)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        None => None,
                    };
                    pad::PadReplCommand::Push {
                        local,
                        remote: clean_rem,
                    }
                }
                PadAction::Pull { remote, local } => {
                    let clean_rem = match remote {
                        Some(r) if r != "." => {
                            let s = pad::validate_safe_rel_path(&r)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        _ => None,
                    };
                    pad::PadReplCommand::Pull {
                        remote: clean_rem,
                        local,
                    }
                }
                PadAction::Ls { subpath } => {
                    let clean_sub = match subpath {
                        Some(r) => {
                            let s = pad::validate_safe_rel_path(&r)?;
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                        None => None,
                    };
                    pad::PadReplCommand::Ls { subpath: clean_sub }
                }
                PadAction::Clean => pad::PadReplCommand::Clean,
            };

            pad::execute_pad_repl_command(&repl_cmd, &transport, &workspace_root).await?;
        }

        Commands::Dev {
            session,
            identity,
            json: json_out,
            action,
        } => {
            let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

            match action.unwrap_or(DevAction::Status {
                session: None,
                json: false,
            }) {
                DevAction::Status {
                    session: sub_session,
                    json: sub_json,
                } => {
                    let json_out = json_out || sub_json;
                    let session = session.or(sub_session);
                    let mut local_sessions = ctx.store.list();
                    let mut active_name = session.clone().or_else(|| {
                        if local_sessions.len() == 1 {
                            local_sessions.keys().next().cloned()
                        } else {
                            None
                        }
                    });
                    if let Some(sn) = active_name.clone() {
                        match ctx.get_fresh_session(&sn, true).await {
                            Ok(Some(fresh)) => {
                                local_sessions.insert(sn, fresh);
                            }
                            Ok(None) => {
                                local_sessions = ctx.store.list();
                                if session.is_none() {
                                    active_name = None;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                    let bridge_info = match active_name.as_deref() {
                        Some(sn) => {
                            let rt_creds = local_sessions
                                .get(sn)
                                .map(|s| (s.url.as_str(), s.token.as_str()));
                            pad::probe_bridge_descriptor_with_runtime(&ctx.http, sn, rt_creds).await
                        }
                        None => json!({ "present": false, "healthy": false }),
                    };
                    let settings = ctx.settings_store.load();
                    let (pad_path, pad_exists, pad_files, pad_bytes, pad_bins) =
                        pad::inspect_local_pad_sandbox(&workspace_root);
                    let ssh_ready = which::which("ssh").is_ok()
                        && ssh::resolve_pubkey(identity.as_deref()).is_ok();
                    if json_out {
                        let doc = json!({
                            "version": env!("CARGO_PKG_VERSION"),
                            "workspace_root": workspace_root.to_string_lossy(),
                            "active_session": active_name,
                            "tracked_sessions": local_sessions.keys().collect::<Vec<_>>(),
                            "bridge": bridge_info,
                            "ssh_ready": ssh_ready,
                            "keepalive_enabled": pad::is_runtime_keepalive_enabled(),
                            "dev_mode_saved": settings.chat_dev_mode.unwrap_or(false),
                            "dev_root_saved": settings.chat_dev_root.unwrap_or(false),
                            "local_pad": {
                                "path": pad_path.to_string_lossy(),
                                "exists": pad_exists,
                                "files": pad_files,
                                "bytes": pad_bytes,
                                "windows_binaries": pad_bins,
                            }
                        });
                        println!("{}", serde_json::to_string_pretty(&doc)?);
                    } else {
                        println!(
                            "[dev] colab v{} | workspace: {}",
                            env!("CARGO_PKG_VERSION"),
                            workspace_root.display()
                        );
                        println!(
                            "  session: {} (tracked: {}) | mux bridge healthy: {} | pad kernel: {} | ssh ready: {} | keepalive: {}",
                            active_name.as_deref().unwrap_or("none"),
                            local_sessions.len(),
                            bridge_info["healthy"].as_bool().unwrap_or(false),
                            if bridge_info["pad_kernel_id"].is_string() { "warm" } else { "cold" },
                            ssh_ready,
                            if pad::is_runtime_keepalive_enabled() { "on" } else { "off" }
                        );
                        println!(
                            "  settings: chat_dev_mode={} | chat_dev_root={}",
                            settings.chat_dev_mode.unwrap_or(false),
                            settings.chat_dev_root.unwrap_or(false)
                        );
                        println!(
                            "  local .colab/pad: exists={} | files={} ({} B) | win binaries={}",
                            pad_exists,
                            pad_files,
                            pad_bytes,
                            if pad_bins.is_empty() {
                                "none".to_string()
                            } else {
                                pad_bins.join(", ")
                            }
                        );
                    }
                }
                DevAction::Exec {
                    session: sub_session,
                    json: sub_json,
                    windows_target,
                    auto_pull,
                    workdir,
                    timeout,
                    command,
                } => {
                    let json_out = json_out || sub_json;
                    let session = session.or(sub_session);
                    let t0 = std::time::Instant::now();
                    let name = ctx.resolve_fast_session_name(session.as_deref()).await?;
                    let Some(s) = ctx.get_fresh_session(&name, false).await? else {
                        eprintln!("[colab] Session '{name}' not found.");
                        std::process::exit(1);
                    };
                    let transport = ctx.build_pad_transport(&s, identity.as_deref()).await?;
                    let tx_kind = transport.kind_label();
                    let _ = pad::ensure_ctl_script(&transport).await;
                    let cmd_joined = join_remote_shell_argv(&command);
                    let sh = pad::build_pad_run_shell_cmd(
                        &cmd_joined,
                        workdir.as_deref(),
                        windows_target,
                    )?;
                    let clamped_t = pad::clamp_tool_timeout_secs(
                        Some(timeout),
                        pad::DEFAULT_PAD_EXEC_TIMEOUT_SECS,
                    );
                    let res = transport.exec_bash_captured(&sh, None, clamped_t).await?;
                    let mut pulled_files = 0usize;
                    let mut pulled_bytes = 0u64;
                    if res.code == 0 && auto_pull {
                        let (cnt, bytes, _) = pad::pull_files_from_pad(
                            &transport,
                            &workspace_root,
                            workdir.as_deref(),
                            None,
                        )
                        .await?;
                        pulled_files = cnt;
                        pulled_bytes = bytes;
                    }
                    if json_out {
                        let doc = json!({
                            "session": s.name,
                            "transport": tx_kind,
                            "windows_target": windows_target,
                            "exit_code": res.code,
                            "elapsed_ms": t0.elapsed().as_millis() as u64,
                            "pulled_files": pulled_files,
                            "pulled_bytes": pulled_bytes,
                            "stdout": res.stdout,
                            "stderr": res.stderr,
                        });
                        println!("{}", serde_json::to_string_pretty(&doc)?);
                    } else {
                        if !res.stdout.is_empty() {
                            print!("{}", res.stdout);
                            if !res.stdout.ends_with('\n') {
                                println!();
                            }
                        }
                        if !res.stderr.is_empty() {
                            eprint!("{}", res.stderr);
                            if !res.stderr.ends_with('\n') {
                                eprintln!();
                            }
                        }
                        if auto_pull && res.code == 0 {
                            eprintln!(
                                "[dev] Pulled {pulled_files} file(s) ({pulled_bytes} B) via {tx_kind} in {}ms.",
                                t0.elapsed().as_millis()
                            );
                        }
                    }
                    if res.code != 0 {
                        std::process::exit(res.code);
                    }
                }
                DevAction::Win {
                    session: sub_session,
                    json: sub_json,
                    pull_before,
                    push_after,
                    root_mode,
                    workdir,
                    sync_subpath,
                    timeout,
                    command,
                } => {
                    let json_out = json_out || sub_json;
                    let session = session.or(sub_session);
                    let t0 = std::time::Instant::now();
                    let maybe_tx = if pull_before || push_after {
                        let name = ctx.resolve_fast_session_name(session.as_deref()).await?;
                        let Some(s) = ctx.get_fresh_session(&name, false).await? else {
                            eprintln!("[colab] Session '{name}' not found.");
                            std::process::exit(1);
                        };
                        Some(ctx.build_pad_transport(&s, identity.as_deref()).await?)
                    } else {
                        None
                    };
                    let cmd_joined = join_powershell_argv(&command);
                    let payload = json!({
                        "command": cmd_joined,
                        "workdir": workdir,
                        "root": root_mode,
                        "sync_from_pad": pull_before,
                        "sync_to_pad": push_after,
                        "sync_subpath": sync_subpath,
                        "timeout_secs": timeout,
                    })
                    .to_string();
                    let (report, summary, exit_code) = pad::execute_win_tool_detailed(
                        maybe_tx.as_ref(),
                        &workspace_root,
                        &payload,
                        timeout,
                        root_mode,
                    )
                    .await;
                    let ok = exit_code == Some(0);
                    if json_out {
                        let doc = json!({
                            "ok": ok,
                            "exit_code": exit_code,
                            "root_mode": root_mode,
                            "summary": summary,
                            "elapsed_ms": t0.elapsed().as_millis() as u64,
                            "report": report,
                        });
                        println!("{}", serde_json::to_string_pretty(&doc)?);
                    } else {
                        println!("[dev] {summary}\n{report}");
                    }
                    if !ok {
                        std::process::exit(exit_code.unwrap_or(1));
                    }
                }
            }
        }

        Commands::Sessions { all_accounts } => {
            let (local, assignments) = ctx.sync_sessions().await?;
            let all_tracked = ctx.store.list();
            let other_tracked: Vec<&SessionState> = if all_accounts {
                let mut v: Vec<&SessionState> = all_tracked
                    .values()
                    .filter(|s| {
                        !s.effective_account()
                            .eq_ignore_ascii_case(&ctx.active_account.alias)
                    })
                    .collect();
                v.sort_by(|a, b| a.name.cmp(&b.name));
                v
            } else {
                Vec::new()
            };

            if assignments.is_empty() && other_tracked.is_empty() {
                println!("[colab] No active sessions found on server.");
                return Ok(());
            }
            let multi_acc = ctx.settings_store.load().accounts.len() > 1 || all_accounts;
            let name_by_ep: HashMap<&str, &str> = local
                .values()
                .map(|s| (s.endpoint.as_str(), s.name.as_str()))
                .collect();
            for a in assignments {
                let name = name_by_ep.get(a.endpoint.as_str()).copied().unwrap_or("?");
                let line = format_session_line(
                    name,
                    &a.endpoint,
                    &a.accelerator,
                    &a.variant_name,
                    &a.machine_shape_name,
                    None,
                );
                if multi_acc {
                    println!("{line} | Account: {}", ctx.active_account.alias);
                } else {
                    println!("{line}");
                }
            }
            for s in other_tracked {
                let line = format_session_line(
                    &s.name,
                    &s.endpoint,
                    &s.accelerator,
                    &s.variant,
                    &s.machine_shape,
                    Some("CACHED"),
                );
                println!("{line} | Account: {}", s.effective_account());
            }
        }

        Commands::Status {
            session,
            all_accounts,
        } => {
            let (local, _) = ctx.sync_sessions().await?;
            let multi_acc = ctx.settings_store.load().accounts.len() > 1 || all_accounts;
            let print_one = |s: &SessionState| {
                let st = match &s.running {
                    Some(r) => format!("BUSY ({r})"),
                    None => "IDLE".to_string(),
                };
                let line = format_session_line(
                    &s.name,
                    &s.endpoint,
                    &s.accelerator,
                    &s.variant,
                    &s.machine_shape,
                    Some(&st),
                );
                if multi_acc {
                    println!("{line} | Account: {}", s.effective_account());
                } else {
                    println!("{line}");
                }
                if let Some((f, cell, ts)) = &s.last_execution {
                    let cell_part = cell
                        .as_deref()
                        .map(|c| format!(" | Cell: {c}"))
                        .unwrap_or_default();
                    println!("  Last Execution: {f}{cell_part} at {ts}");
                }
            };

            if let Some(target) = session {
                if let Some(s) = ctx.store.get(&target) {
                    print_one(&s);
                } else {
                    eprintln!("[colab] Session '{target}' not found.");
                    std::process::exit(1);
                }
            } else {
                let combined: Vec<SessionState> = if all_accounts {
                    let mut v: Vec<SessionState> = ctx.store.list().into_values().collect();
                    v.sort_by(|a, b| a.name.cmp(&b.name));
                    v
                } else {
                    let mut v: Vec<SessionState> = local.into_values().collect();
                    v.sort_by(|a, b| a.name.cmp(&b.name));
                    v
                };
                if combined.is_empty() {
                    println!("[colab] No active sessions.");
                } else {
                    for s in &combined {
                        print_one(s);
                    }
                }
            }
        }

        Commands::Stop { session, all } => {
            if all && session.is_some() {
                eprintln!("[colab] Cannot use --all with -s/--session.");
                std::process::exit(2);
            }
            if all {
                let (sessions, assignments) = ctx.sync_sessions().await?;
                let untracked = crate::client::filter_untracked_assignments(
                    &assignments,
                    sessions.values().map(|s| s.endpoint.as_str()),
                );
                if sessions.is_empty() && untracked.is_empty() {
                    println!("[colab] No active sessions.");
                    return Ok(());
                }
                for (name, s) in &sessions {
                    ctx.stop_one(name, s, "user_requested").await?;
                }
                if !untracked.is_empty() {
                    let client = ctx.client().await?;
                    for a in &untracked {
                        eprintln!(
                            "[colab] Stopping untracked remote session '{}' ({})...",
                            a.endpoint, a.accelerator
                        );
                        client.unassign(&a.endpoint).await?;
                    }
                }
                let total = sessions.len() + untracked.len();
                if untracked.is_empty() {
                    println!("[colab] Stopped {} session(s).", total);
                } else {
                    println!(
                        "[colab] Stopped {} session(s) ({} tracked, {} untracked).",
                        total,
                        sessions.len(),
                        untracked.len()
                    );
                }
                return Ok(());
            }

            if session.is_none() {
                let (local, assignments) = ctx.sync_sessions().await?;
                let untracked = crate::client::filter_untracked_assignments(
                    &assignments,
                    local.values().map(|s| s.endpoint.as_str()),
                );
                if local.is_empty() {
                    if untracked.is_empty() {
                        println!("[colab] No active sessions.");
                        return Ok(());
                    }
                    if untracked.len() == 1 {
                        let found = untracked[0];
                        eprintln!(
                            "[colab] Stopping untracked remote session '{}' ({})...",
                            found.endpoint, found.accelerator
                        );
                        let client = ctx.client().await?;
                        client.unassign(&found.endpoint).await?;
                        println!("[colab] Session terminated.");
                        return Ok(());
                    }
                    eprintln!(
                        "[colab] Multiple untracked remote sessions active. Specify `-s <endpoint>` or `--all`:"
                    );
                    for a in &untracked {
                        eprintln!(
                            "  {}",
                            format_session_line(
                                "?",
                                &a.endpoint,
                                &a.accelerator,
                                &a.variant_name,
                                &a.machine_shape_name,
                                None
                            )
                        );
                    }
                    std::process::exit(1);
                }
            }

            let name = match session.as_deref() {
                Some(explicit) => explicit.to_string(),
                None => ctx.resolve_session_name(None).await?,
            };
            if state::validate_session_name(&name).is_ok() {
                if let Some(s) = ctx.get_fresh_session(&name, true).await? {
                    ctx.stop_one(&name, &s, "user_requested").await?;
                    println!("[colab] Session terminated.");
                    return Ok(());
                }
            }

            let client = ctx.client().await?;
            let assignments = client.list_assignments(Some(&ctx.settings_store)).await?;
            match crate::client::resolve_untracked_assignment_query(&assignments, &name) {
                Ok(Some(found)) => {
                    eprintln!(
                        "[colab] Stopping untracked remote session '{}' ({})...",
                        found.endpoint, found.accelerator
                    );
                    client.unassign(&found.endpoint).await?;
                    let _ = ctx.store.remove_by_endpoint(&found.endpoint);
                    println!("[colab] Session terminated.");
                }
                Err(ambiguous) => {
                    eprintln!(
                        "[colab] Ambiguous session prefix '{name}'; matches: {}",
                        ambiguous.join(", ")
                    );
                    std::process::exit(1);
                }
                Ok(None) => {
                    eprintln!("[colab] Session '{name}' not found.");
                    std::process::exit(1);
                }
            }
        }

        Commands::RestartKernel { session } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let mut rt = ColabRuntime::new(
                ctx.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );
            if let Err(e) = rt.restart_kernel().await {
                match ctx.recover_401_or_prune_terminal(&s, &e).await {
                    Ok(Some(fresh)) => {
                        rt = ColabRuntime::new(
                            ctx.http.clone(),
                            &fresh.url,
                            &fresh.token,
                            fresh.kernel_id.clone(),
                            fresh.session_id.clone(),
                        );
                        rt.restart_kernel().await?;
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
            ctx.sync_runtime_kernel_state(&name, &rt)?;
        }

        Commands::Url {
            session,
            host,
            open,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let Some(s) = ctx.store.get(&name) else {
                eprintln!("[colab] Session '{name}' not found.");
                std::process::exit(1);
            };
            let backend_path = format!("/tun/m/{}", s.endpoint);
            let dbu_val = urlencoding::encode(&backend_path);
            let connect_url = format!(
                "{host}/notebooks/empty.ipynb?dbu={dbu_val}#datalabBackendUrl={host}{backend_path}"
            );
            println!("{connect_url}");
            if open {
                let _ = open::that(&connect_url);
            }
        }

        Commands::Ls { session, path } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            let data = contents.list_dir(&path).await?;
            ctx.history
                .log_event(&name, "file_operation", json!({ "op": "ls", "path": path }));

            if data["type"].as_str() == Some("directory") {
                if let Some(items) = data["content"].as_array() {
                    let mut entries: Vec<(bool, &str)> = items
                        .iter()
                        .filter_map(|it| {
                            let is_dir = it["type"].as_str() == Some("directory");
                            it["name"].as_str().map(|n| (!is_dir, n))
                        })
                        .collect();
                    entries.sort();
                    for (not_dir, item_name) in entries {
                        let suffix = if !not_dir { "/" } else { "" };
                        println!("{item_name}{suffix}");
                    }
                }
            } else if let Some(n) = data["name"].as_str() {
                println!("{n}");
            }
        }

        Commands::Rm { session, path } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            contents.rm(&path).await?;
            ctx.history
                .log_event(&name, "file_operation", json!({ "op": "rm", "path": path }));
            println!("[colab] Deleted {path}");
        }

        Commands::Upload {
            session,
            local_path,
            remote_path,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            if !local_path.is_file() {
                eprintln!("[colab] Local file '{}' not found.", local_path.display());
                std::process::exit(1);
            }
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            contents.upload(&local_path, &remote_path).await?;
            ctx.history.log_event(
                &name,
                "file_operation",
                json!({ "op": "upload", "local": local_path, "remote": remote_path }),
            );
            println!(
                "[colab] Uploaded '{}' to '{remote_path}'",
                local_path.display()
            );
        }

        Commands::Download {
            session,
            remote_path,
            local_path,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);
            contents.download(&remote_path, &local_path).await?;
            ctx.history.log_event(
                &name,
                "file_operation",
                json!({ "op": "download", "remote": remote_path, "local": local_path }),
            );
            println!(
                "[colab] Downloaded '{remote_path}' to '{}'",
                local_path.display()
            );
        }

        Commands::Edit {
            session,
            remote_path,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let contents = ContentsClient::new(ctx.http.clone(), &s);

            let ext = Path::new(&remote_path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{e}"))
                .unwrap_or_default();

            let tmp = tempfile::Builder::new().suffix(&ext).tempfile()?;
            let tmp_path = tmp.into_temp_path();

            if let Err(err) = contents.download(&remote_path, &tmp_path).await {
                if err
                    .downcast_ref::<HttpStatusError>()
                    .and_then(|err| err.status)
                    != Some(StatusCode::NOT_FOUND)
                {
                    return Err(err);
                }
            }
            let hash_before = Sha256::digest(fs::read(&tmp_path)?);

            let editor_raw = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "notepad.exe".to_string());
            let (editor_prog, editor_args) = split_editor_command(&editor_raw)?;

            let status = Command::new(&editor_prog)
                .args(&editor_args)
                .arg(&tmp_path)
                .status()?;
            anyhow::ensure!(status.success(), "Editor exited with {status}");

            let hash_after = Sha256::digest(fs::read(&tmp_path)?);
            if hash_after != hash_before {
                contents.upload(&tmp_path, &remote_path).await?;
                ctx.history.log_event(
                    &name,
                    "file_operation",
                    json!({ "op": "edit", "remote": remote_path }),
                );
                println!("[colab] Edited and uploaded '{remote_path}'");
            } else {
                println!("[colab] No changes made to '{remote_path}'");
            }
        }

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

        Commands::Drivemount {
            session,
            path,
            force_remount,
            timeout,
        } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let client = ctx.client_for_account(s.effective_account()).await?;
            let (code, ws_timeout) = build_drivemount_plan(&path, force_remount, timeout);

            println!("[colab] Mounting Google Drive to '{path}' on {name}...");
            ctx.store.update_session(&name, |entry| {
                entry.running = Some("automation(drivemount)".to_string());
            })?;
            let _running_guard = SessionRunningGuard::new(&ctx.store, &name);
            ctx.history.log_event(
                &name,
                "automation",
                json!({
                    "op": "drivemount",
                    "path": path,
                    "force_remount": force_remount,
                    "timeout_secs": timeout,
                    "outer_ws_timeout_secs": ws_timeout,
                    "code": code,
                }),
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
                .execute_code(
                    &code,
                    true,
                    Some(ws_timeout),
                    Some(&mut hook),
                    Some((&client, &s.endpoint)),
                )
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
                json!({ "op": "drivemount", "outputs": outputs }),
            );
            exit_on_kernel_error(&outputs);
        }

        Commands::Auth {
            session,
            json: top_json,
            action,
        } => {
            if action.is_none() && session.is_some() {
                ctx.run_vm_auth(session.as_deref()).await?;
                return Ok(());
            }

            match action.unwrap_or(AuthAction::Status { json: false }) {
                AuthAction::Status { json: sub_json } => {
                    ctx.print_whoami_or_status(top_json || sub_json).await?;
                }
                AuthAction::Vm {
                    session: sub_session,
                } => {
                    let target_s = sub_session.or(session);
                    ctx.run_vm_auth(target_s.as_deref()).await?;
                }
                AuthAction::Login {
                    alias,
                    prefer,
                    no_browser,
                } => {
                    if ctx.auth_provider == AuthProvider::Adc {
                        anyhow::bail!(
                            "`colab auth login` manages OAuth2 accounts. For ADC, run `gcloud auth application-default login`."
                        );
                    }
                    if no_browser {
                        std::env::set_var("COLAB_NO_BROWSER", "1");
                    }
                    let (chosen_alias, info) = login_oauth_account(
                        &ctx.http,
                        ctx.oauth_cfg_path.as_deref(),
                        alias.as_deref(),
                        prefer,
                        &ctx.settings_store,
                    )
                    .await?;
                    println!(
                        "[colab] Signed in as '{}' ({}){}.",
                        chosen_alias,
                        info.email.as_deref().unwrap_or("OAuth2 token stored"),
                        if prefer {
                            " [pinned as preferred_user]"
                        } else {
                            " [set as last_user]"
                        }
                    );
                }
                AuthAction::List { json: sub_json } => {
                    let want_json = top_json || sub_json;
                    let settings = ctx.settings_store.load();
                    let tracked = ctx.store.list();
                    let mut aliases: BTreeSet<String> = settings.accounts.keys().cloned().collect();
                    if aliases.is_empty()
                        || has_keyring_token_for_account(DEFAULT_USER_ID)
                        || tracked
                            .values()
                            .any(|s| s.effective_account() == DEFAULT_USER_ID)
                    {
                        aliases.insert(DEFAULT_USER_ID.to_string());
                    }

                    let mut rows = Vec::new();
                    for alias in aliases {
                        let meta = settings.accounts.get(&alias);
                        let has_tok = has_keyring_token_for_account(&alias);
                        let active_vms = tracked
                            .values()
                            .filter(|s| s.effective_account().eq_ignore_ascii_case(&alias))
                            .count();
                        let is_active = ctx.active_account.alias == alias;
                        let is_pref = settings.preferred_user.as_deref() == Some(alias.as_str());
                        let is_last = settings.last_user.as_deref() == Some(alias.as_str());
                        rows.push(json!({
                            "alias": alias,
                            "email": meta.and_then(|m| m.email.clone()),
                            "active": is_active,
                            "preferred": is_pref,
                            "last_used": is_last,
                            "keyring_token": has_tok,
                            "quota_project": meta.and_then(|m| m.quota_project.clone()),
                            "secret_count": meta.map(|m| m.secret_keys.len()).unwrap_or(0),
                            "tracked_sessions": active_vms,
                        }));
                    }

                    if want_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "active_account": ctx.active_account.alias,
                                "resolution_source": ctx.active_account.source.as_str(),
                                "preferred_user": settings.preferred_user,
                                "last_user": settings.last_user,
                                "accounts": rows,
                            }))?
                        );
                    } else {
                        println!(
                            "[colab] Configured Accounts (active: '{}' via {}):",
                            ctx.active_account.alias,
                            ctx.active_account.source.as_str()
                        );
                        for r in &rows {
                            let mark = if r["active"].as_bool() == Some(true) {
                                "*"
                            } else {
                                " "
                            };
                            let alias = r["alias"].as_str().unwrap_or("");
                            let email = r["email"].as_str().unwrap_or("<not recorded>");
                            let mut tags = Vec::new();
                            if r["preferred"].as_bool() == Some(true) {
                                tags.push("preferred");
                            }
                            if r["last_used"].as_bool() == Some(true) {
                                tags.push("last");
                            }
                            if r["keyring_token"].as_bool() == Some(true) {
                                tags.push("logged-in");
                            } else {
                                tags.push("logged-out");
                            }
                            let vms = r["tracked_sessions"].as_u64().unwrap_or(0);
                            println!(
                                " {mark} {alias:14} | {email:30} | VMs: {vms} | [{}]",
                                tags.join(", ")
                            );
                        }
                    }
                }
                AuthAction::Switch { account, prefer } => {
                    let settings = ctx.settings_store.load();
                    let resolved = resolve_account_identifier(&settings, &account)?;
                    if !settings.accounts.contains_key(&resolved)
                        && !has_keyring_token_for_account(&resolved)
                    {
                        anyhow::bail!(
                            "Account '{resolved}' is not logged in yet. Run `colab auth login --alias {resolved}` first."
                        );
                    }
                    let res_copy = resolved.clone();
                    ctx.settings_store.update(|st| {
                        st.last_user = Some(res_copy.clone());
                        if prefer {
                            st.preferred_user = Some(res_copy);
                        }
                        Ok(())
                    })?;
                    if !prefer
                        && settings
                            .preferred_user
                            .as_deref()
                            .is_some_and(|p| p != resolved)
                    {
                        println!(
                            "[colab] Updated last_user -> '{resolved}' (note: preferred_user '{}' still takes priority; pass `--prefer` or `colab auth prefer --clear` to override).",
                            settings.preferred_user.as_deref().unwrap_or("")
                        );
                    } else {
                        println!(
                            "[colab] Switched active account -> '{resolved}'{}.",
                            if prefer {
                                " (pinned as preferred_user)"
                            } else {
                                ""
                            }
                        );
                    }
                }
                AuthAction::Prefer { account, clear } => {
                    if clear {
                        ctx.settings_store.update(|st| {
                            st.preferred_user = None;
                            Ok(())
                        })?;
                        println!(
                            "[colab] Cleared preferred_user (will follow last_user / default)."
                        );
                    } else if let Some(q) = account {
                        let settings = ctx.settings_store.load();
                        let resolved = resolve_account_identifier(&settings, &q)?;
                        let res_copy = resolved.clone();
                        ctx.settings_store.update(|st| {
                            st.preferred_user = Some(res_copy.clone());
                            st.last_user = Some(res_copy);
                            Ok(())
                        })?;
                        println!("[colab] Pinned preferred_user -> '{resolved}'.");
                    } else {
                        let settings = ctx.settings_store.load();
                        println!(
                            "[colab] preferred_user: {} | last_user: {} | effective: '{}' (via {})",
                            settings.preferred_user.as_deref().unwrap_or("<unset>"),
                            settings.last_user.as_deref().unwrap_or("<unset>"),
                            ctx.active_account.alias,
                            ctx.active_account.source.as_str()
                        );
                    }
                }
                AuthAction::Logout { account, all } => {
                    ctx.execute_logout(account.as_deref(), all).await?;
                }
                AuthAction::Token => {
                    let tok = get_access_token_for_account(
                        &ctx.http,
                        ctx.oauth_cfg_path.as_deref(),
                        ctx.auth_provider,
                        &ctx.active_account.alias,
                        false,
                        Some(&ctx.settings_store),
                    )
                    .await?;
                    println!("{tok}");
                }
                AuthAction::Secret { action } => {
                    ctx.execute_secret_action(action, top_json)?;
                }
            }
        }

        Commands::Log {
            session,
            lines,
            event_type,
            output,
        } => {
            if let Some(path) = &output {
                history_export_extension(path)?;
            }
            if session.is_none() && output.is_none() {
                let list = ctx.history.list_sessions();
                if list.is_empty() {
                    println!("[colab] No session history found.");
                } else {
                    println!("[colab] Sessions with history logs:");
                    for n in list {
                        println!("  {n}");
                    }
                }
                return Ok(());
            }

            let mut events = if let Some(name) = &session {
                state::validate_session_name(name)?;
                anyhow::ensure!(
                    ctx.history.has_history(name)? || ctx.store.get(name).is_some(),
                    "No session or recorded history found for '{name}'."
                );
                ctx.history.read_history(name)?
            } else {
                let mut events = Vec::new();
                for name in ctx.history.list_sessions_checked()? {
                    events.extend(ctx.history.read_history(&name)?);
                }
                events.sort_by(|left, right| {
                    let timestamp = |event: &Value| {
                        event["timestamp"]
                            .as_str()
                            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                    };
                    timestamp(left).cmp(&timestamp(right))
                });
                events
            };
            if let Some(et) = event_type {
                events.retain(|e| e["event_type"].as_str() == Some(et.as_str()));
            }
            if let Some(n) = lines {
                if events.len() > n {
                    events = events.split_off(events.len() - n);
                }
            }

            if let Some(out_path) = output {
                export_history(
                    &events,
                    session.as_deref().unwrap_or("All sessions"),
                    &out_path,
                )?;
            } else if events.is_empty() {
                println!("[colab] No matching history entries.");
            } else {
                for ev in events {
                    let ts = ev["timestamp"]
                        .as_str()
                        .unwrap_or("")
                        .split('.')
                        .next()
                        .unwrap_or("")
                        .replace('T', " ");
                    let et = ev["event_type"].as_str().unwrap_or("unknown");
                    match et {
                        "execution" => {
                            let preview: String = ev["code"]
                                .as_str()
                                .unwrap_or("")
                                .trim()
                                .lines()
                                .next()
                                .unwrap_or("")
                                .chars()
                                .take(60)
                                .collect();
                            println!("[{ts}] EXEC: {preview}...");
                        }
                        "file_operation" => {
                            let p = ev["path"]
                                .as_str()
                                .or_else(|| ev["remote"].as_str())
                                .unwrap_or("");
                            println!("[{ts}] FILE: {} {p}", ev["op"].as_str().unwrap_or(""));
                        }
                        "automation" => {
                            println!("[{ts}] AUTO: {}", ev["op"].as_str().unwrap_or(""));
                        }
                        _ => println!("[{ts}] EVENT: {et}"),
                    }
                }
            }
        }

        Commands::Ssh {
            session,
            proxy_mode,
            identity,
            hardware,
            rm,
            force,
            ssh_mode,
            cmd,
        } => {
            if proxy_mode && !cmd.is_empty() {
                eprintln!("[colab] --proxy-mode takes no command.");
                std::process::exit(2);
            }

            // 1. Remote one-off command mode: `colab ssh [-s S] -- CMD`
            if !cmd.is_empty() {
                let name = ctx.resolve_session_name(session.as_deref()).await?;
                let s = ctx.require_fresh_session(&name).await?;
                if force {
                    ssh::kill_stale_sshd(ctx.http.clone(), &s).await;
                }
                if hardware.allocation_options_set() {
                    eprintln!(
                       "[colab] Allocation flags ignored: they only apply to a newly created runtime."
                   );
                }
                if rm {
                    eprintln!("[colab] --rm ignored with -- CMD.");
                }
                let proxy_cmd = ssh::build_proxy_command_line_ext(
                    &s.name,
                    identity.as_deref(),
                    "cmd",
                    ctx.auth_provider,
                    ctx.config_override.as_deref(),
                    &ctx.proxy_forward_flags_for_session(Some(&s)),
                )?;
                let code = ssh::spawn_remote_cmd_ssh(&proxy_cmd, identity.as_deref(), &cmd);
                std::process::exit(code);
            }

            // 2. OpenSSH ProxyCommand WebSocket-stdio bridge mode (`--proxy-mode`)
            if proxy_mode {
                auth::set_noninteractive_mode(true);
                let (s, created) = if ssh_mode == "cmd" {
                    let name = ctx.resolve_session_name(session.as_deref()).await?;
                    (ctx.require_fresh_session(&name).await?, false)
                } else if let Some(ref req_name) = session {
                    state::validate_session_name(req_name)?;
                    if ctx.store.get(req_name).is_none() {
                        let created_s = ctx
                            .create_session(req_name.clone(), &hardware, Some("ssh"))
                            .await?;
                        (created_s, true)
                    } else {
                        (ctx.require_fresh_session(req_name).await?, false)
                    }
                } else {
                    let name = ctx.resolve_session_name(None).await?;
                    (ctx.require_fresh_session(&name).await?, false)
                };

                if (hardware.allocation_options_set()) && !created && ssh_mode != "cmd" {
                    eprintln!(
                       "[colab] Allocation flags ignored: they only apply to a newly created runtime."
                   );
                }
                if force {
                    ssh::kill_stale_sshd(ctx.http.clone(), &s).await;
                }

                let pubkey = match ssh::resolve_pubkey(identity.as_deref()) {
                    Ok(pk) => pk,
                    Err(code) => std::process::exit(code),
                };
                let ws_url = ssh::build_ssh_ws_url(&s, &ssh_mode)?;
                let bridge_code = ssh::run_proxy_bridge(&ws_url, &pubkey).await;

                if rm {
                    let _ = ctx.stop_one(&s.name, &s, "ssh_rm").await;
                }
                std::process::exit(bridge_code);
            }

            // 3. Interactive SSH shell (`colab ssh`)
            let has_account_sessions = ctx.store.list().values().any(|st| {
                st.effective_account()
                    .eq_ignore_ascii_case(&ctx.active_account.alias)
            });
            let (s, created) = if session.is_none() && !has_account_sessions {
                let name = Uuid::new_v4().simple().to_string()[..6].to_string();
                let created_s = ctx.create_session(name, &hardware, Some("ssh")).await?;
                (created_s, true)
            } else {
                let name = ctx.resolve_session_name(session.as_deref()).await?;
                (ctx.require_fresh_session(&name).await?, false)
            };

            if (hardware.allocation_options_set()) && !created {
                eprintln!(
                    "[colab] Allocation flags ignored: they only apply to a newly created runtime."
                );
            }
            if rm && !created {
                eprintln!(
                   "[colab] --rm ignored: only a runtime auto-created by `colab ssh` is removed on exit."
               );
            }
            if force {
                ssh::kill_stale_sshd(ctx.http.clone(), &s).await;
            }

            // Fail fast on missing SSH key before spawning ssh.exe
            if let Err(code) = ssh::resolve_pubkey(identity.as_deref()) {
                std::process::exit(code);
            }

            let proxy_cmd = ssh::build_proxy_command_line_ext(
                &s.name,
                identity.as_deref(),
                "interactive",
                ctx.auth_provider,
                ctx.config_override.as_deref(),
                &ctx.proxy_forward_flags_for_session(Some(&s)),
            )?;
            let exit_code = ssh::spawn_interactive_ssh(&proxy_cmd, identity.as_deref());

            if created && rm {
                let _ = ctx.stop_one(&s.name, &s, "ssh_rm").await;
            }
            std::process::exit(exit_code);
        }
        Commands::Chat {
            session,
            identity,
            port,
            remote_port,
            system,
            prompt,
            max_tokens,
            temperature,
            preset_dir,
            no_preset,
            max_attach_bytes,
            resume,
            endpoint,
            think,
            web,
            dev,
        } => {
            let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

            let (chosen, refreshed) = if endpoint.is_some() {
                (None, Vec::new())
            } else {
                if let Some(ref sname) = session {
                    state::validate_session_name(sname)?;
                }
                let refreshed = ctx.list_fresh_sessions().await;
                let picked = chat::pick_or_bootstrap_session(
                    &refreshed,
                    session.as_deref(),
                    &workspace_root,
                )?;
                (picked, refreshed)
            };

            let (chosen_session_obj, pad_kernel) = match chosen.as_deref() {
                Some(sn) => {
                    let existing = refreshed.into_iter().find(|s| s.name == sn);
                    let resolved = match existing {
                        Some(s) => Some(s),
                        None => ctx
                            .get_fresh_session(sn, true)
                            .await
                            .ok()
                            .flatten()
                            .or_else(|| ctx.store.get(sn)),
                    };
                    let pk = resolved.as_ref().map(|s| {
                        pad::PadKernelParams::for_scratchpad(
                            ctx.http.clone(),
                            &s.name,
                            &s.url,
                            &s.token,
                        )
                    });
                    (resolved, pk)
                }
                None => (None, None),
            };
            let chat_proxy_flags = ctx.proxy_forward_flags_for_session(chosen_session_obj.as_ref());
            async {
                let ka_session = chosen.clone();
                let ka_kernel = pad_kernel.clone();
                let chat_fut = chat::run_chat_with_pad_kernel(
                    chat::ChatOptions {
                        identity,
                        port,
                        remote_port,
                        system,
                        prompt,
                        max_tokens,
                        temperature,
                        preset_dir,
                        no_preset,
                        max_attach_bytes,
                        resume,
                        endpoint,
                        think,
                        web,
                        dev,
                        proxy_flags: chat_proxy_flags,
                    },
                    chosen.as_deref(),
                    ctx.auth_provider,
                    ctx.config_override.as_deref(),
                    &workspace_root,
                    pad_kernel,
                );
                let keepalive_fut = async {
                    if !pad::is_runtime_keepalive_enabled() {
                        std::future::pending::<()>().await;
                    }
                    match (ka_session.as_deref(), ka_kernel.as_ref()) {
                        (Some(sn), Some(kp)) => {
                            let seed_url = kp.url.clone();
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            if let Ok(Some(fresh)) = ctx.get_fresh_session(sn, true).await {
                                pad::update_live_session_creds(
                                    sn,
                                    &seed_url,
                                    &fresh.url,
                                    &fresh.token,
                                );
                            }
                            let _ = pad::touch_runtime_keepalive(sn, kp).await;
                            let mut tick =
                                tokio::time::interval(std::time::Duration::from_secs(240));
                            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            let _ = tick.tick().await;
                            loop {
                                tick.tick().await;
                                if let Ok(Some(fresh)) = ctx.get_fresh_session(sn, true).await {
                                    pad::update_live_session_creds(
                                        sn,
                                        &seed_url,
                                        &fresh.url,
                                        &fresh.token,
                                    );
                                }
                                let _ = pad::touch_runtime_keepalive(sn, kp).await;
                            }
                        }
                        _ => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    res = chat_fut => res,
                    _ = keepalive_fut => unreachable!(),
                }
            }
            .await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod flag_tests {
    use super::*;
    use clap::error::ErrorKind;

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
        assert!(
            Cli::try_parse_from(["colab", "dev", "status", "-s", "coder-lab", "--json"]).is_ok()
        );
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
            Cli::try_parse_from(["colab", "dev", "--json", "win", "--root", "cargo", "check"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from(["colab", "dev", "win", "--json", "--root", "cargo", "check"])
                .is_ok()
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
        assert!(
            Cli::try_parse_from(["colab", "auth", "login", "--alias", "work", "--prefer"]).is_ok()
        );
        assert!(Cli::try_parse_from(["colab", "auth", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["colab", "auth", "switch", "work"]).is_ok());
        assert!(Cli::try_parse_from(["colab", "auth", "prefer", "--clear"]).is_ok());
        assert!(
            Cli::try_parse_from(["colab", "auth", "secret", "set", "HF_TOKEN", "--stdin"]).is_ok()
        );
        assert!(Cli::try_parse_from(["colab", "auth", "userdata", "list", "--json"]).is_ok());
        assert!(
            Cli::try_parse_from(["colab", "auth", "secrets", "get", "HF_TOKEN", "--reveal"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from(["colab", "attach", "gpu-g4-s-1234", "-s", "browser-g4"]).is_ok()
        );
        assert!(Cli::try_parse_from(["colab", "specs", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["colab", "usage", "--json"]).is_ok());
        assert!(Cli::try_parse_from([
            "colab",
            "drivemount",
            "--force-remount",
            "--timeout",
            "120"
        ])
        .is_ok());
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
        assert!(
            Cli::try_parse_from(["colab", "exec", "-f", "a.py", "--code", "print(42)"]).is_err()
        );
        assert!(Cli::try_parse_from(["colab", "secret", "set", "HF_TOKEN", "--stdin"]).is_ok());
        assert!(Cli::try_parse_from([
            "colab", "secrets", "get", "HF_TOKEN", "--global", "--reveal"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["colab", "userdata", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["colab", "secret", "list", "--global", "--json"]).is_ok());
        assert!(
            Cli::try_parse_from(["colab", "auth", "secret", "list", "--global", "--json"]).is_ok()
        );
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

    fn find_working_python3() -> Option<(String, Vec<&'static str>)> {
        let candidates: &[(&str, &[&str])] = &[("python", &[]), ("python3", &[]), ("py", &["-3"])];
        for &(bin, prefix_args) in candidates {
            let mut cmd = std::process::Command::new(bin);
            cmd.args(prefix_args)
                .args(["-c", "import ast, sys; assert sys.version_info >= (3, 8)"]);
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    return Some((bin.to_string(), prefix_args.to_vec()));
                }
            }
        }
        None
    }

    #[test]
    fn v061_all_embedded_python_snippets_parse_ast_and_execute_secret_injection() {
        let mut stored = BTreeMap::new();
        stored.insert(
            "HF_TOKEN".to_string(),
            "hf_tricky'\"\\slash\nline\u{2028}sep\u{2029}para".to_string(),
        );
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
        }

        // Verify no raw U+2028/U+2029 line terminators leak unescaped into generated Python literals.
        assert!(!exec_setup.contains('\u{2028}'));
        assert!(!exec_setup.contains('\u{2029}'));
        assert!(!run_setup.contains('\u{2028}'));

        let Some((py_bin, py_prefix)) = find_working_python3() else {
            assert!(
                std::env::var_os("COLAB_REQUIRE_PYTHON_AST_TEST").is_none(),
                "COLAB_REQUIRE_PYTHON_AST_TEST=1 set, but no working Python 3.8+ interpreter was found"
            );
            return;
        };

        let setup_pass1 = build_silent_runtime_setup_py("pass", &stored, &cli_envs);
        let mut stored_pass2 = BTreeMap::new();
        stored_pass2.insert("SECOND_PASS_ONLY".to_string(), "fresh_val".to_string());
        let setup_pass2 = build_silent_runtime_setup_py("pass", &stored_pass2, &[]);

        let payload_json = serde_json::json!({
            "snippets": snippets.iter().map(|(k, v)| (*k, *v)).collect::<Vec<_>>(),
            "setup_pass1": setup_pass1,
            "setup_pass2": setup_pass2,
            "expected_hf": "hf_tricky'\"\\slash\nline\u{2028}sep\u{2029}para",
        });

        let harness = r#"import ast, json, os, sys
payload = json.loads(sys.stdin.buffer.read().decode("utf-8"))
for label, src in payload["snippets"]:
    ast.parse(src, filename=label)

ns = {}
exec(compile(payload["setup_pass1"], "<setup_pass1>", "exec"), ns, ns)
assert "_colab_cli_apply_secrets" not in ns
assert os.environ["HF_TOKEN"] == payload["expected_hf"]
assert os.environ["SHARED_KEY"] == "from_cli_override"
assert os.environ["ONE_OFF_ENV"] == "ephemeral_1"

from google.colab import userdata
assert userdata.get("HF_TOKEN") == payload["expected_hf"]
assert userdata.get("SHARED_KEY") == "from_cli_override"
assert userdata.get("ONE_OFF_ENV") == "ephemeral_1"
assert userdata._colab_cli_orig_get is None

try:
    userdata.get("MISSING_SECRET")
    raise AssertionError("expected SecretNotFoundError")
except userdata.SecretNotFoundError:
    pass

# Second warm-kernel pass must swap _vault cleanly without chaining _cli_userdata_get closures.
exec(compile(payload["setup_pass2"], "<setup_pass2>", "exec"), ns, ns)
assert userdata._colab_cli_orig_get is None
assert userdata.get("SECOND_PASS_ONLY") == "fresh_val"
try:
    userdata.get("ONE_OFF_ENV")
    raise AssertionError("stale ONE_OFF_ENV should not remain in userdata._vault on pass 2")
except userdata.SecretNotFoundError:
    pass
"#;

        let mut child = std::process::Command::new(&py_bin)
            .args(&py_prefix)
            .args(["-c", harness])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn python3 AST harness");
        {
            use std::io::Write;
            let stdin = child.stdin.as_mut().expect("piped stdin");
            stdin
                .write_all(payload_json.to_string().as_bytes())
                .expect("write payload_json");
        }
        let out = child.wait_with_output().expect("wait python3 AST harness");
        assert!(
            out.status.success(),
            "Python AST/runtime validation failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
