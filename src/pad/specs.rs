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

pub(super) fn is_safe_version_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && !s.starts_with('-')
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

pub(super) fn is_safe_pkg_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s.contains("..")
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '@' | '/' | '.' | '-' | '_' | '+' | '=' | '~')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolchainKind {
    Rust,
    Zig,
    C,
    Node,
    Python,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainSpec {
    pub kind: ToolchainKind,
    pub version: String,
}

impl ToolchainSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let t = raw.trim();
        if t.is_empty() {
            bail!("Empty toolchain specification.");
        }
        let (name_raw, ver_opt) = match t.split_once('@') {
            Some((n, v)) => (n.trim(), Some(v.trim())),
            None => (t, None),
        };
        let (kind, default_ver) = match name_raw.to_ascii_lowercase().as_str() {
            "rust" | "rustc" | "cargo" => (ToolchainKind::Rust, "stable"),
            "zig" => (ToolchainKind::Zig, "latest"),
            "c" | "cc" | "cpp" | "c++" => (ToolchainKind::C, "zig"),
            "node" | "nodejs" | "npm" => (ToolchainKind::Node, "lts"),
            "python" | "py" | "uv" => (ToolchainKind::Python, "3.13"),
            other => bail!(
                "Unknown toolchain '{other}'. Supported: rust, zig, c, node, python (e.g. zig@latest, rust@1.85.0, rust@win, c@gcc, node@22, python@3.12)."
            ),
        };
        let ver = ver_opt.unwrap_or(default_ver);
        if !is_safe_version_token(ver) {
            bail!("Invalid toolchain version token '{ver}'.");
        }
        Ok(Self {
            kind,
            version: ver.to_string(),
        })
    }

    pub fn to_ctl_arg(&self) -> String {
        let k = match self.kind {
            ToolchainKind::Rust => "rust",
            ToolchainKind::Zig => "zig",
            ToolchainKind::C => "c",
            ToolchainKind::Node => "node",
            ToolchainKind::Python => "python",
        };
        format!("{k}@{}", self.version)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadPackageSpec {
    CargoAdd(String),
    CargoBinstall(String),
    NpmInstall(String),
    UvPipInstall(String),
    GitClone {
        repo: String,
        git_ref: Option<String>,
        dir: Option<String>,
    },
    ZigFetch(String),
}

impl PadPackageSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim().trim_start_matches('@');
        let Some((prefix_raw, rest_raw)) = trimmed.split_once(':') else {
            bail!(
                "Package spec '{raw}' needs an ecosystem prefix: crate:<name>, binstall:<bin>, npm:<pkg>, pypi:<pkg>, gh:<owner/repo>, or zig:<url>."
            );
        };
        let rest = rest_raw.trim();
        if rest.is_empty() {
            bail!("Missing package target after '{prefix_raw}:'.");
        }

        match prefix_raw.to_ascii_lowercase().as_str() {
            "crate" | "crates" | "cargo" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe crate specifier '{rest}'.");
                }
                Ok(Self::CargoAdd(rest.to_string()))
            }
            "binstall" | "bin" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe cargo-binstall specifier '{rest}'.");
                }
                Ok(Self::CargoBinstall(rest.to_string()))
            }
            "npm" | "node" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe npm package specifier '{rest}'.");
                }
                Ok(Self::NpmInstall(rest.to_string()))
            }
            "pypi" | "pip" | "uv" | "py" => {
                if !is_safe_pkg_token(rest) {
                    bail!("Unsafe PyPI package specifier '{rest}'.");
                }
                Ok(Self::UvPipInstall(rest.replace('@', "==")))
            }
            "gh" | "github" => Self::parse_gh_clone(rest, None),
            "zig" => {
                let https_p = concat!("https", "://");
                let http_p = concat!("http", "://");
                if !(rest.starts_with(https_p) || rest.starts_with(http_p))
                    || rest.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"')
                {
                    bail!("Zig package spec expects a clean HTTP(S) tarball URL.");
                }
                Ok(Self::ZigFetch(rest.to_string()))
            }
            other => bail!(
                "Unsupported package prefix '{other}:'. Use crate:, binstall:, npm:, pypi:, gh:, or zig:."
            ),
        }
    }

    pub fn parse_gh_clone(raw_repo: &str, custom_dir: Option<&str>) -> Result<Self> {
        let clean = raw_repo
            .trim()
            .trim_start_matches('@')
            .strip_prefix("gh:")
            .unwrap_or(raw_repo.trim());

        let (owner_repo, git_ref) = match clean.split_once('@') {
            Some((lhs, rhs)) if !rhs.is_empty() => (lhs.trim(), Some(rhs.trim().to_string())),
            _ => (clean, None),
        };
        let (owner, repo_raw) = owner_repo
            .split_once('/')
            .ok_or_else(|| anyhow!("Expected GitHub repo 'owner/repo[@ref]', got '{raw_repo}'."))?;
        let repo = repo_raw.trim_end_matches(".git");
        if !is_safe_version_token(owner) || !is_safe_version_token(repo) || repo.contains('/') {
            bail!("Invalid GitHub owner/repo in '{raw_repo}'.");
        }
        if let Some(ref r) = git_ref {
            if !is_safe_version_token(r) {
                bail!("Invalid Git ref '{r}'.");
            }
        }
        let dir = match custom_dir {
            Some(d) => {
                let safe = validate_safe_rel_path(d)?;
                if safe.is_empty() {
                    None
                } else {
                    Some(safe)
                }
            }
            None => None,
        };
        Ok(Self::GitClone {
            repo: format!("{owner}/{repo}"),
            git_ref,
            dir,
        })
    }

    pub fn to_shell_snippet(&self) -> String {
        match self {
            Self::CargoAdd(spec) => {
                let q = shell_single_quote(spec);
                format!(
                    "if [ ! -f Cargo.toml ]; then cargo init --bin --name pad_app .; fi && cargo add -- {q}"
                )
            }
            Self::CargoBinstall(spec) => {
                let q = shell_single_quote(spec);
                format!("cargo-binstall -y --no-symlinks -- {q}")
            }
            Self::NpmInstall(spec) => {
                let q = shell_single_quote(spec);
                format!(
                    "if [ ! -f package.json ]; then npm init -y >/dev/null; fi && npm install -- {q}"
                )
            }
            Self::UvPipInstall(spec) => {
                let q = shell_single_quote(spec);
                format!(
                    "if [ ! -d .venv ]; then uv venv .venv; fi && uv pip install --python .venv/bin/python -- {q}"
                )
            }
            Self::GitClone { repo, git_ref, dir } => {
                let gh_url = format!(
                    "{}/{repo}.git",
                    concat!("https", "://", "github", ".", "com")
                );
                let target_dir = dir
                    .clone()
                    .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or("repo").to_string());
                let q_url = shell_single_quote(&gh_url);
                let q_dir = shell_single_quote(&target_dir);
                match git_ref {
                    Some(r) => {
                        let q_ref = shell_single_quote(r);
                        format!(
                            "rm -rf -- {q_dir} && git clone --depth 1 --branch {q_ref} -- {q_url} {q_dir}"
                        )
                    }
                    None => format!("rm -rf -- {q_dir} && git clone --depth 1 -- {q_url} {q_dir}"),
                }
            }
            Self::ZigFetch(url) => {
                let q = shell_single_quote(url);
                format!("zig fetch --save {q}")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadTemplate {
    Rust,
    Zig,
    C,
    Cuda,
    Node,
    Python,
}

impl PadTemplate {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" | "cargo" => Ok(Self::Rust),
            "zig" => Ok(Self::Zig),
            "c" | "cc" => Ok(Self::C),
            "cuda" | "cu" | "nvcc" => Ok(Self::Cuda),
            "node" | "js" | "ts" | "npm" => Ok(Self::Node),
            "python" | "py" | "uv" => Ok(Self::Python),
            other => bail!(
                "Unknown template '{other}'. Supported templates: rust, zig, c, cuda, node, python."
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadReplCommand {
    Status,
    Help,
    Auto {
        enable: Option<bool>,
        save: bool,
    },
    Win {
        enable: Option<bool>,
        save: bool,
    },
    Use(Vec<ToolchainSpec>),
    Add(Vec<PadPackageSpec>),
    Clone {
        spec: PadPackageSpec,
    },
    Init {
        template: PadTemplate,
        name: Option<String>,
    },
    Run {
        command: String,
        windows_target: bool,
        auto_pull: bool,
    },
    Push {
        local: Option<String>,
        remote: Option<String>,
    },
    Pull {
        remote: Option<String>,
        local: Option<String>,
    },
    Ls {
        subpath: Option<String>,
    },
    Clean,
}

impl PadReplCommand {
    pub fn parse(line: &str) -> Option<Result<Self>> {
        let trimmed = line.trim();
        let rest = if trimmed == "/pad" {
            ""
        } else {
            trimmed
                .strip_prefix("/pad ")
                .or_else(|| trimmed.strip_prefix("/pad\t"))?
                .trim()
        };

        if rest.is_empty() || rest.eq_ignore_ascii_case("status") {
            return Some(Ok(Self::Status));
        }
        if rest.eq_ignore_ascii_case("help") || rest == "?" {
            return Some(Ok(Self::Help));
        }
        if rest.eq_ignore_ascii_case("clean") {
            return Some(Ok(Self::Clean));
        }

        let (sub, tail_raw) = match rest.split_once(char::is_whitespace) {
            Some((s, t)) => (s, t.trim()),
            None => (rest, ""),
        };

        Some(match sub.to_ascii_lowercase().as_str() {
            "auto" => {
                let mut save = false;
                let mut enable: Option<bool> = None;
                for tok in tail_raw.split_whitespace() {
                    match tok.to_ascii_lowercase().as_str() {
                        "--save" => save = true,
                        "on" | "true" | "1" => enable = Some(true),
                        "off" | "false" | "0" => enable = Some(false),
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /pad auto [on|off] [--save] (unexpected '{other}')"
                            )))
                        }
                    }
                }
                Ok(Self::Auto { enable, save })
            }
            "win" => {
                let mut save = false;
                let mut enable: Option<bool> = None;
                for tok in tail_raw.split_whitespace() {
                    match tok.to_ascii_lowercase().as_str() {
                        "--save" => save = true,
                        "on" | "true" | "1" => enable = Some(true),
                        "off" | "false" | "0" => enable = Some(false),
                        other => {
                            return Some(Err(anyhow!(
                                "Usage: /pad win [on|off] [--save] (unexpected '{other}')"
                            )))
                        }
                    }
                }
                Ok(Self::Win { enable, save })
            }
            "use" => {
                if tail_raw.is_empty() {
                    Err(anyhow!(
                        "Usage: /pad use <rust[@ver|win]|zig[@ver]|c[@zig|gcc]|node[@ver]|python[@ver]>..."
                    ))
                } else {
                    tail_raw
                        .split_whitespace()
                        .map(ToolchainSpec::parse)
                        .collect::<Result<Vec<_>>>()
                        .map(Self::Use)
                }
            }
            "add" => {
                if tail_raw.is_empty() {
                    Err(anyhow!(
                        "Usage: /pad add <crate:name|binstall:bin|npm:pkg|pypi:pkg|gh:owner/repo>..."
                    ))
                } else {
                    tail_raw
                        .split_whitespace()
                        .map(PadPackageSpec::parse)
                        .collect::<Result<Vec<_>>>()
                        .map(Self::Add)
                }
            }
            "clone" => {
                let mut parts = tail_raw.split_whitespace();
                let Some(repo) = parts.next() else {
                    return Some(Err(anyhow!("Usage: /pad clone <owner/repo[@ref]> [dir]")));
                };
                let dir = parts.next();
                PadPackageSpec::parse_gh_clone(repo, dir).map(|spec| Self::Clone { spec })
            }
            "init" => {
                let mut parts = tail_raw.split_whitespace();
                let Some(lang) = parts.next() else {
                    return Some(Err(anyhow!(
                        "Usage: /pad init <rust|zig|c|cuda|node|python> [dir]"
                    )));
                };
                let name_res = match parts.next() {
                    Some(n) => validate_safe_rel_path(n)
                        .map(|s| if s.is_empty() { None } else { Some(s) }),
                    None => Ok(None),
                };
                match (PadTemplate::parse(lang), name_res) {
                    (Ok(template), Ok(name)) => Ok(Self::Init { template, name }),
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            }
            "run" | "exec" => {
                let mut win = false;
                let mut pull = false;
                let mut rem = tail_raw;
                loop {
                    if let Some(after) = rem.strip_prefix("--win ") {
                        win = true;
                        rem = after.trim_start();
                    } else if let Some(after) = rem.strip_prefix("--pull ") {
                        pull = true;
                        rem = after.trim_start();
                    } else {
                        break;
                    }
                }
                if rem.is_empty() {
                    Err(anyhow!("Usage: /pad run [--win] [--pull] <command>"))
                } else {
                    Ok(Self::Run {
                        command: rem.to_string(),
                        windows_target: win,
                        auto_pull: pull,
                    })
                }
            }
            "push" => {
                let mut parts = tail_raw.split_whitespace();
                let local = parts.next().map(str::to_string);
                let remote = match parts.next() {
                    Some(r) => match validate_safe_rel_path(r) {
                        Ok(s) if !s.is_empty() => Some(s),
                        Ok(_) => None,
                        Err(e) => return Some(Err(e)),
                    },
                    None => None,
                };
                Ok(Self::Push { local, remote })
            }
            "pull" => {
                let mut parts = tail_raw.split_whitespace();
                let remote = match parts.next() {
                    Some(r) if r != "." => match validate_safe_rel_path(r) {
                        Ok(s) if !s.is_empty() => Some(s),
                        Ok(_) => None,
                        Err(e) => return Some(Err(e)),
                    },
                    _ => None,
                };
                let local = parts.next().map(str::to_string);
                Ok(Self::Pull { remote, local })
            }
            "ls" | "files" => {
                let subpath = if tail_raw.is_empty() {
                    None
                } else {
                    match validate_safe_rel_path(tail_raw) {
                        Ok(s) if !s.is_empty() => Some(s),
                        Ok(_) => None,
                        Err(e) => return Some(Err(e)),
                    }
                };
                Ok(Self::Ls { subpath })
            }
            other => Err(anyhow!(
                "Unknown /pad subcommand '{other}'. Try `/pad help` (status, use, add, clone, init, run, push, pull, ls, clean, auto)."
            )),
        })
    }
}

pub fn format_pad_help() -> &'static str {
    "[colab] Remote Colab Scratchpad (/content/scratch/work <-> .colab/pad):\n\
     \x20 /pad [status]                      Show warm toolchain versions, CPU/disk, and workspace files\n\
     \x20 /pad use <lang[@ver]>...           Switch/install prebuilt rust (@stable|@nightly|@1.85.0|@win), zig, c (@zig|@gcc), node, python\n\
     \x20 /pad add <prefix:pkg>...           Install crate:, binstall:, npm:, pypi:, gh:, or zig: packages\n\
     \x20 /pad clone <owner/repo[@ref]>      Shallow git clone (--depth 1) into remote scratchpad\n\
     \x20 /pad init <rust|zig|c|cuda|node|py> Scaffold a project template in /content/scratch/work\n\
     \x20 /pad run [--win] [--pull] <cmd>    Run throttled build/test on Colab (--win sets Windows target; --pull syncs on exit 0)\n\
     \x20 /pad push [local] [remote_sub]     Push clean local files (skipping target/, node_modules/, .venv/)\n\
     \x20 /pad pull [remote_sub] [local_dir] Pull clean sources & release binaries to .colab/pad/\n\
     \x20 /pad ls [subpath] | /pad clean     List or wipe /content/scratch/work (keeps .toolchains warm)\n\
     \x20 /pad auto [on|off] [--save]        Let the LLM write, compile, and verify code in /content/scratch/work\n     \x20 /pad win [on|off] [--save]         Let the LLM pull & execute .exe commands natively on Windows in .colab/pad"
}
