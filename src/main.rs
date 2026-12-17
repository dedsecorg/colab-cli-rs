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
use auth::{clear_oauth_token, get_access_token, AuthProvider};
use chrono::{Duration, Local, Utc};
use clap::{CommandFactory, Parser, Subcommand};
use client::{
    format_consumption_status, hardware_label, shape_display_label, Accelerator, AllocationTarget,
    AssignPolicy, ColabClient, ContentsClient, HttpStatusError, Variant,
};
use regex::Regex;
use reqwest::{Client, StatusCode};
use runtime::{
    exit_code_from_outputs, is_terminal_error, is_unauthorized_error, render_output_item,
    ColabRuntime,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use state::{HistoryLogger, SessionState, SettingsStore, StateStore};
use std::collections::HashMap;
use std::fs;
use std::io::{self, IsTerminal, Read};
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
    /// List all active sessions
    Sessions,
    /// Show session status
    Status {
        #[arg(short = 's', long)]
        session: Option<String>,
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
    /// Execute code or a notebook (.py / .ipynb / stdin) in a session
    Exec {
        #[arg(short = 's', long)]
        session: Option<String>,
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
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
    },
    /// Authenticate with Google inside the remote VM
    #[command(hide = true)]
    Auth {
        #[arg(short = 's', long)]
        session: Option<String>,
    },
    /// Show account compute-unit usage rate and balance
    Usage,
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
    /// Sign out by clearing local OAuth2 credentials
    Logout,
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
    /// [debug] Print active credentials' identity, scopes, and expiry
    #[command(hide = true)]
    Whoami,
    /// [debug] Probe whether active credentials can access Public and Tunnel APIs
    #[command(name = "test-public-api", hide = true)]
    TestPublicApi,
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
}

impl AppContext {
    fn new(cli: &Cli, use_public_api_flag: Option<bool>) -> Result<Self> {
        Ok(Self {
            http: Client::builder().user_agent("colab-cli").build()?,
            store: StateStore::new(cli.config.as_deref())?,
            settings_store: SettingsStore::new()?,
            history: HistoryLogger::new()?,
            oauth_cfg_path: cli.client_oauth_config.clone(),
            config_override: cli.config.clone(),
            auth_provider: cli.auth,
            use_public_api_flag,
        })
    }

    fn proxy_forward_flags(&self) -> ssh::ProxyForwardFlags {
        ssh::ProxyForwardFlags {
            oauth_config_path: self.oauth_cfg_path.clone(),
            use_public_api: self.use_public_api_flag,
        }
    }

    async fn client(&self) -> Result<ColabClient> {
        let token = get_access_token(
            &self.http,
            self.oauth_cfg_path.as_deref(),
            self.auth_provider,
            false,
        )
        .await?;
        let use_pub = self
            .use_public_api_flag
            .unwrap_or_else(|| self.settings_store.load().use_public_api);
        Ok(ColabClient::new(
            self.http.clone(),
            token,
            use_pub,
            auth::quota_project(self.auth_provider),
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
        let initial_local = self.store.list();
        let client = self.client().await?;
        let assignments = client.list_assignments(Some(&self.settings_store)).await?;

        if initial_local.is_empty() && self.store.list().is_empty() {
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

        let (local, pruned_names) = self.store.reconcile_assignments(&remote_by_ep)?;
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
        Ok((local, assignments))
    }

    async fn resolve_session_name(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(s) = explicit {
            state::validate_session_name(s)?;
            return Ok(s.to_string());
        }
        let local = self.store.list();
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
        let local = self.store.list();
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
                    &self.proxy_forward_flags(),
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
        let local = self.store.list();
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
        let client = self.client().await?;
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
        };

        self.store.add(&s)?;
        pad::clear_local_pad_bridge_info(&name);
        let mut ev = json!({
            "endpoint": endpoint,
            "variant": s.variant,
            "accelerator": s.accelerator,
            "machine_shape": s.machine_shape,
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
        let client = self.client().await?;
        client.unassign(&s.endpoint).await?;
        self.store.remove(name)?;
        pad::clear_local_pad_bridge_info(name);
        self.history
            .log_event(name, "session_terminated", json!({ "reason": reason }));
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

        Commands::Logout => {
            if ctx.auth_provider == AuthProvider::Adc {
                println!(
                   "[colab] Using --auth=adc. Run 'gcloud auth application-default revoke' to sign out."
               );
                return Ok(());
            }
            let removed = clear_oauth_token()?;
            println!(
                "{}",
                if removed {
                    "[colab] Logged out."
                } else {
                    "[colab] Already logged out."
                }
            );
            let _ = ctx.settings_store.update(|settings| {
                settings.public_api_supported = None;
                settings.tunnel_api_supported = None;
                Ok(())
            });

            let active_count = ctx.store.clear_all_proxy_tokens().unwrap_or(0);
            if active_count > 0 {
                eprintln!(
                    "[colab] Warning: {active_count} local session(s) may still be running on the previous account."
                );
            }
        }

        Commands::Whoami => {
            let token = get_access_token(
                &ctx.http,
                ctx.oauth_cfg_path.as_deref(),
                ctx.auth_provider,
                true,
            )
            .await?;
            let info: Value = ctx
                .http
                .post("https://oauth2.googleapis.com/tokeninfo")
                .form(&[("access_token", token.as_str())])
                .send()
                .await
                .map_err(|e| e.without_url())?
                .error_for_status()
                .map_err(|e| e.without_url())
                .context("tokeninfo lookup failed")?
                .json()
                .await
                .map_err(|e| e.without_url())?;

            let email = info["email"]
                .as_str()
                .unwrap_or("<unavailable: token has no userinfo.email scope>");
            let aud = info["audience"]
                .as_str()
                .or_else(|| info["aud"].as_str())
                .unwrap_or("<none>");
            let exp_str = info["expires_in"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| info["expires_in"].as_i64())
                .map(|secs| format!("{}m", secs / 60))
                .unwrap_or_else(|| "<unknown>".to_string());

            println!("Auth provider: {}", ctx.auth_provider.as_str());
            println!("Email:         {email}");
            println!("Audience:      {aud}");
            println!("Expires in:    {exp_str}");
            let mut scopes: Vec<&str> = info["scope"]
                .as_str()
                .unwrap_or("")
                .split_whitespace()
                .collect();
            if scopes.is_empty() {
                println!("Scopes:        <none>");
            } else {
                scopes.sort_unstable();
                println!("Scopes:");
                for sc in scopes {
                    println!("  - {sc}");
                }
            }
        }

        Commands::TestPublicApi => {
            let client = ctx.client().await?;
            let (pub_ok, tun_ok) = client.check_api_access(&ctx.settings_store).await;
            println!(
                "Public API (colaboratory.googleapis.com): {}",
                if pub_ok { "OK" } else { "FAILED" }
            );
            println!(
                "Tunnel API (colab.research.google.com):   {}",
                if tun_ok { "OK" } else { "FAILED" }
            );
        }

        Commands::Usage => {
            let client = ctx.client().await?;
            let ccu = client.get_ccu_info().await?;
            println!("{}", format_consumption_status(&ccu));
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

        Commands::Sessions => {
            let (local, assignments) = ctx.sync_sessions().await?;
            if assignments.is_empty() {
                println!("[colab] No active sessions found on server.");
                return Ok(());
            }
            let name_by_ep: HashMap<&str, &str> = local
                .values()
                .map(|s| (s.endpoint.as_str(), s.name.as_str()))
                .collect();
            for a in assignments {
                let name = name_by_ep.get(a.endpoint.as_str()).copied().unwrap_or("?");
                println!(
                    "{}",
                    format_session_line(
                        name,
                        &a.endpoint,
                        &a.accelerator,
                        &a.variant_name,
                        &a.machine_shape_name,
                        None
                    )
                );
            }
        }

        Commands::Status { session } => {
            let (local, _) = ctx.sync_sessions().await?;
            let print_one = |s: &SessionState| {
                let st = match &s.running {
                    Some(r) => format!("BUSY ({r})"),
                    None => "IDLE".to_string(),
                };
                println!(
                    "{}",
                    format_session_line(
                        &s.name,
                        &s.endpoint,
                        &s.accelerator,
                        &s.variant,
                        &s.machine_shape,
                        Some(&st)
                    )
                );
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
            } else if local.is_empty() {
                println!("[colab] No active sessions.");
            } else {
                for s in local.values() {
                    print_one(s);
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
            output_image,
            timeout,
            env,
        } => {
            let envs = parse_env_vars(&env);
            let env_prelude = build_env_prelude(&envs);
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;

            let mut notebook_json: Option<Value> = None;
            // (cell_index_in_nb, code_str, optional_id)
            let mut blocks: Vec<(Option<usize>, String, Option<String>)> = Vec::new();

            if let Some(ref fpath) = file {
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
                    eprintln!("[colab] Error: No input provided. Pipe code or provide -f <file>.");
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

            const EXEC_PREFLIGHT_PY: &str =
                "import os, warnings; warnings.filterwarnings('ignore', message='To exit: use'); \
                os.makedirs('/content', exist_ok=True); os.chdir('/content')";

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
                let full_code = format!("{env_prelude}{raw_code}");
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
                let setup_py = (step_idx == 0).then_some(EXEC_PREFLIGHT_PY);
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

                ctx.history.log_event(
                    &name,
                    "execution",
                    json!({
                        "code": full_code,
                        "outputs": outputs,
                        "cell_index": if blocks.len() > 1 { Some(step_idx) } else { None },
                        "cell_id": cid,
                    }),
                );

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

            const REPL_PREFLIGHT_PY: &str =
                "import os; os.makedirs('/content', exist_ok=True); os.chdir('/content')";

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
                        Some(REPL_PREFLIGHT_PY),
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
                                    Some(REPL_PREFLIGHT_PY),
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
                .execute_code(REPL_PREFLIGHT_PY, false, Some(30.0), None, None)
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
                            .execute_code(REPL_PREFLIGHT_PY, false, Some(30.0), None, None)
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
            let argv_json = serde_json::to_string(&argv_vec)?;

            let payload = format!(
                "import sys, warnings\n\
               sys.argv = {argv_json}\n\
               __name__ = '__main__'\n\
               warnings.filterwarnings('ignore', message=\"To exit: use\")\n\
               {}{stripped_body}",
                build_env_prelude(&envs)
            );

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
                        Some("import os; os.makedirs('/content', exist_ok=True); os.chdir('/content')"),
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
                ctx.history.log_event(
                    &name,
                    "execution",
                    json!({ "code": payload, "outputs": outputs, "via": "run" }),
                );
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

            let py_list = serde_json::to_string(&cmd_items)?;
            let code = format!(
                "import subprocess, sys\n\
               packages = {py_list}\n\
               try:\n\
               \x20   subprocess.check_call(['uv', 'pip', 'install', '--system'] + packages)\n\
               \x20   print('Installation Complete (via uv)!')\n\
               except Exception:\n\
               \x20   subprocess.check_call([sys.executable, '-m', 'pip', 'install'] + packages)\n\
               \x20   print('Installation Complete (via pip)!')\n"
            );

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

        Commands::Drivemount { session, path } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let client = ctx.client().await?;
            let code = format!("from google.colab import drive\ndrive.mount({path:?})");

            println!("[colab] Mounting Google Drive to '{path}' on {name}...");
            ctx.store.update_session(&name, |entry| {
                entry.running = Some("automation(drivemount)".to_string());
            })?;
            let _running_guard = SessionRunningGuard::new(&ctx.store, &name);
            ctx.history.log_event(
                &name,
                "automation",
                json!({ "op": "drivemount", "path": path, "code": code }),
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
                    Some(600.0),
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

        Commands::Auth { session } => {
            let name = ctx.resolve_session_name(session.as_deref()).await?;
            let s = ctx.require_fresh_session(&name).await?;
            let code = "import os\nos.environ['USE_AUTH_EPHEM'] = '0'\nfrom google.colab import auth\nauth.authenticate_user()";
            println!("[colab] Starting Google Auth flow on {name}...");
            let mut rt = ColabRuntime::new(
                ctx.http.clone(),
                &s.url,
                &s.token,
                s.kernel_id.clone(),
                s.session_id.clone(),
            );
            let mut hook = |out: &Value| render_output_item(out, None, false);
            let auth_res = rt
                .execute_code(code, true, Some(600.0), Some(&mut hook), None)
                .await;
            ctx.sync_runtime_kernel_state(&name, &rt)?;
            let outputs = auth_res?;
            ctx.history.log_event(
                &name,
                "automation_result",
                json!({ "op": "auth", "outputs": outputs }),
            );
            exit_on_kernel_error(&outputs);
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
                    &ctx.proxy_forward_flags(),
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
            let (s, created) = if session.is_none() && ctx.store.list().is_empty() {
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
                &ctx.proxy_forward_flags(),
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

            let pad_kernel = match chosen.as_deref() {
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
                    resolved.map(|s| {
                        pad::PadKernelParams::for_scratchpad(
                            ctx.http.clone(),
                            &s.name,
                            &s.url,
                            &s.token,
                        )
                    })
                }
                None => None,
            };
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
                        proxy_flags: ctx.proxy_forward_flags(),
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
}
