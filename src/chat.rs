#![allow(dead_code, unused_imports)]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::ssh;

mod backend;
mod editor;
mod mentions;
mod metrics;
mod prefs;
mod repl;
mod slash;
mod stream;
mod transcript;

#[cfg(test)]
mod tests_context;
#[cfg(test)]
mod tests_wire;

pub use self::backend::pick_or_bootstrap_session;
pub use self::mentions::resolve_preset_dir;
pub use self::prefs::ThinkingMode;
pub use self::repl::{run_chat, run_chat_with_pad_kernel};

use self::backend::*;
use self::editor::*;
use self::mentions::*;
use self::metrics::*;
use self::prefs::*;
use self::slash::*;
use self::stream::*;
use self::transcript::*;

const DEFAULT_PINNED_BUDGET_BYTES: usize = 16 * 1024;
const DEFAULT_ATTACH_BUDGET_BYTES: usize = 64 * 1024;

const IGNORED_DIR_NAMES: &[&str] = &[
    ".git",
    "target",
    "targets",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".idea",
    ".vscode",
    "dist",
    "build",
];

const IGNORED_FILE_NAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
];

#[derive(Clone, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Clone)]
struct TranscriptTurn {
    role: String,
    content: String,
    removed_from_context: bool,
}

#[derive(Default)]
struct SharedClipboardState {
    last_ctrl_a: Option<Instant>,
    last_alt_c: Option<Instant>,
    last_user_prompt: Option<String>,
    last_model_reply: Option<String>,
    transcript: Vec<TranscriptTurn>,
    workspace_root: PathBuf,
    user_system_override: Option<String>,
    last_saved_transcript_len: usize,
    source_ledger: crate::browse::SourceLedger,
    pad_transport: Option<crate::pad::PadTransport>,
    pad_auto_enabled: bool,
    win_exec_enabled: bool,
    emoji_enabled: bool,
    configured_tool_hops: usize,
    win_timeout_secs: u64,
    dev_mode_enabled: bool,
    dev_root_enabled: bool,
}

impl SharedClipboardState {
    fn format_full_transcript(&self) -> String {
        let mut out = String::new();
        for turn in &self.transcript {
            let tag = match turn.role.as_str() {
                "user" => "## User",
                "assistant" => "## Assistant",
                "system" => "## System",
                other => other,
            };
            if turn.removed_from_context {
                out.push_str(&format!(
                    "{tag} [removed from model context]\n{}\n\n",
                    turn.content
                ));
            } else {
                out.push_str(&format!("{tag}\n{}\n\n", turn.content));
            }
        }
        out.trim_end().to_string()
    }
}

const RETAINED_LEDGER_BEGIN: &str = "--- BEGIN RETAINED SOURCE LEDGER ---\n";
const RETAINED_LEDGER_END: &str = "\n--- END RETAINED SOURCE LEDGER ---\n\n";

struct ChatHelper {
    workspace_root: PathBuf,
}

struct SmartEnterHandler;

struct SmartCtrlAHandler {
    shared: Arc<Mutex<SharedClipboardState>>,
}

struct SmartAltCHandler {
    shared: Arc<Mutex<SharedClipboardState>>,
}

#[derive(Default)]
struct LoadedTranscript {
    user_system_override: Option<String>,
    active_messages: Vec<ChatMessage>,
    transcript_turns: Vec<TranscriptTurn>,
    sources: Vec<crate::browse::SourceEntry>,
}

struct SmartAltSHandler {
    shared: Arc<Mutex<SharedClipboardState>>,
}

pub struct ChatOptions {
    pub identity: Option<String>,
    pub port: u16,
    pub remote_port: u16,
    pub system: Option<String>,
    pub prompt: Option<String>,
    pub max_tokens: i64,
    pub temperature: f64,
    pub preset_dir: Option<PathBuf>,
    pub no_preset: bool,
    pub max_attach_bytes: usize,
    pub resume: Option<String>,
    pub endpoint: Option<String>,
    pub think: Option<String>,
    pub web: Option<String>,
    pub dev: Option<String>,
    pub proxy_flags: ssh::ProxyForwardFlags,
}

#[derive(Clone, Debug, Default)]
struct TurnMetrics {
    cache_tokens: Option<u64>,
    prompt_eval_tokens: Option<u64>,
    prompt_tok_per_sec: Option<f64>,
    gen_tokens: Option<u64>,
    gen_tok_per_sec: Option<f64>,
    prompt_total_override: Option<u64>,
    total_tokens_override: Option<u64>,
    elapsed_secs: f64,
    emitted_chunks: u64,
    tool_hops_used: usize,
    prior_hops_gen_tokens: u64,
    prior_hops_gen_secs: f64,
}

#[derive(Clone, Debug)]
struct ContextStats {
    tokens_per_byte: f64,
    last_exact_context_tokens: Option<u64>,
    trimmed_messages_total: usize,
}

impl Default for ContextStats {
    fn default() -> Self {
        Self {
            // Code-heavy prompts average ~3.4 bytes/token (~0.294 tok/byte)
            tokens_per_byte: 1.0 / 3.4,
            last_exact_context_tokens: None,
            trimmed_messages_total: 0,
        }
    }
}

enum StreamOutcome {
    Completed(String, TurnMetrics),
    EmptyCompletion(String, TurnMetrics),
    Aborted(String, TurnMetrics),
    Disconnected(String, String),
}

const UNLIMITED_TOOL_HOPS: usize = 64;
const MAX_TRANSIENT_TOOL_WIRE_BYTES: usize = 384 * 1024;
const MAX_SSE_LINE_BUFFER_BYTES: usize = 8 * 1024 * 1024;
#[allow(dead_code)]
const MAX_WEB_TOOL_HOPS: usize = 6;
