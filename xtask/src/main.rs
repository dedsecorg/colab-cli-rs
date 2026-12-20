use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{Datelike, Timelike, Utc};
use clap::{Parser, Subcommand};
use flate2::write::DeflateEncoder;
use flate2::Compression;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

const PACKAGE_IDENTIFIER: &str = "dedsecorg.ColabCli";
const MANIFEST_VERSION: &str = "1.10.0";
const AKA_SCHEMA_HOST: &str = concat!("https", "://", "aka", ".ms");
const GH_PUBLISHER_URL: &str = concat!("https", "://", "github", ".com", "/dedsecorg");
const GH_REPO_URL: &str = concat!("https", "://", "github", ".com", "/dedsecorg/colab-cli-rs");
const GH_API_BASE: &str = concat!("https", "://", "api.github", ".com");

const REPO_FILES_IN_ZIP: &[&str] = &["LICENSE", "NOTICE", "README.md", "SKILL.md"];

#[derive(Parser, Debug)]
#[command(
    name = "xtask",
    about = "Native pure-Rust build, CI, release packaging, and WinGet automation for colab-cli"
)]
struct Cli {
    #[command(subcommand)]
    command: XtaskCommand,
}

#[derive(Subcommand, Debug)]
enum XtaskCommand {
    /// Generate WinGet v1.10.0 version, defaultLocale, and installer YAML manifests.
    WingetManifests(WingetManifestsArgs),
    /// Validate WinGet YAML manifests and run a dual-architecture generator smoke test.
    VerifyWinget {
        /// Directory containing dedsecorg.ColabCli*.yaml (defaults to packaging/winget).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Allow single-architecture (x64-only) installer manifest (used for local dist/winget).
        #[arg(long)]
        allow_single_arch: bool,
        /// Skip the in-tempdir dual-architecture generator smoke test.
        #[arg(long)]
        skip_smoke: bool,
        /// Also invoke `winget validate --manifest <dir>` when winget.exe is on PATH.
        #[arg(long)]
        run_winget_cli: bool,
    },
    /// Run `cargo audit` on root Cargo.lock.
    CiAudit,
    /// Smoke-test a compiled `colab.exe` release binary (PE header, docs, completions, JSON update status).
    SmokeBinary {
        /// Path to compiled colab.exe.
        #[arg(long)]
        bin: PathBuf,
    },
    /// Package a target-architecture release `.zip`, standalone `.exe`, and `.sha256` checksum.
    PackageArch(PackageArchArgs),
    /// Combine x86_64 and arm64 release assets and emit (or smoke-test) dual-arch WinGet manifests.
    PackageRelease {
        /// Directory containing downloaded dual-arch release assets (defaults to dist/release-assets).
        #[arg(long)]
        assets_dir: Option<PathBuf>,
    },
    /// Query GitHub API for microsoft/winget-pkgs catalog state and open PRs (replaces .NET HttpClient).
    CheckWingetPr {
        /// Optional release tag override (falls back to RELEASE_TAG).
        #[arg(long)]
        release_tag: Option<String>,
    },
    /// Build a local x86_64 release distribution (`dist/*.zip`, `dist/colab.exe.sha256`, `dist/winget/*.yaml`).
    Dist {
        /// Optional package version override (defaults to root Cargo.toml version).
        #[arg(long)]
        version: Option<String>,
        /// Optional destination path to safely sync the built `colab.exe` (with NTFS `.prev.exe` fallback).
        #[arg(long)]
        sync_bin: Option<PathBuf>,
        /// Skip running `cargo build --release` before packaging.
        #[arg(long)]
        no_build: bool,
    },
}

#[derive(clap::Args, Debug, Clone)]
struct PackageArchArgs {
    /// Architecture label (`x86_64` or `arm64`).
    #[arg(long)]
    arch: String,
    /// Rust target triple (`x86_64-pc-windows-msvc` or `aarch64-pc-windows-msvc`).
    #[arg(long)]
    target: String,
    /// Standalone executable asset filename (`colab.exe` or `colab-arm64.exe`).
    #[arg(long)]
    standalone_exe: String,
    /// Optional ref type override (falls back to GITHUB_REF_TYPE).
    #[arg(long)]
    ref_type: Option<String>,
    /// Optional release tag override (falls back to RELEASE_TAG).
    #[arg(long)]
    release_tag: Option<String>,
    /// Optional commit SHA override (falls back to GITHUB_SHA).
    #[arg(long)]
    sha: Option<String>,
    /// Output directory for release assets (defaults to dist/release-assets).
    #[arg(long)]
    out_dir: Option<PathBuf>,
}

#[derive(clap::Args, Debug, Clone)]
struct WingetManifestsArgs {
    /// Package version (leading 'v' is stripped automatically).
    #[arg(long)]
    version: String,
    /// Path to x64 `.zip` archive to hash.
    #[arg(long)]
    zip_path: Option<PathBuf>,
    /// Explicit 64-character hex SHA-256 digest for x64 `.zip`.
    #[arg(long)]
    installer_sha256: Option<String>,
    /// Optional path to arm64 `.zip` archive to hash.
    #[arg(long)]
    arm64_zip_path: Option<PathBuf>,
    /// Optional explicit 64-character hex SHA-256 digest for arm64 `.zip`.
    #[arg(long)]
    arm64_installer_sha256: Option<String>,
    /// Release date (`YYYY-MM-DD`, defaults to today UTC).
    #[arg(long)]
    release_date: Option<String>,
    /// Optional custom x64 InstallerUrl.
    #[arg(long)]
    installer_url: Option<String>,
    /// Optional custom arm64 InstallerUrl.
    #[arg(long)]
    arm64_installer_url: Option<String>,
    /// Output directory (defaults to `packaging/winget`).
    #[arg(long)]
    out_dir: Option<PathBuf>,
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate sits inside workspace root")
        .to_path_buf()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = workspace_root();
    match cli.command {
        XtaskCommand::WingetManifests(args) => {
            let out = generate_winget_manifests(&root, &args)?;
            println!(
                "[winget] Wrote {PACKAGE_IDENTIFIER} v{} manifests to '{}' ({}).",
                out.clean_version,
                out.out_dir.display(),
                out.arch_summary
            );
        }
        XtaskCommand::VerifyWinget {
            dir,
            allow_single_arch,
            skip_smoke,
            run_winget_cli,
        } => {
            let target_dir = dir.unwrap_or_else(|| root.join("packaging").join("winget"));
            let ver = verify_winget_dir(&target_dir, !allow_single_arch)?;
            println!(
                "[winget] Verified {} v{ver} manifests in '{}' (dual_arch={}).",
                PACKAGE_IDENTIFIER,
                target_dir.display(),
                !allow_single_arch
            );
            if !skip_smoke {
                run_winget_generator_smoke_test(&root)?;
                println!("[winget] Dual-architecture generator smoke test passed.");
            }
            if run_winget_cli {
                maybe_run_winget_cli_validate(&target_dir)?;
            }
        }
        XtaskCommand::CiAudit => {
            run_ci_audit(&root)?;
        }
        XtaskCommand::SmokeBinary { bin } => {
            let exe = if bin.is_absolute() {
                bin
            } else {
                root.join(bin)
            };
            run_smoke_binary(&root, &exe)?;
        }
        XtaskCommand::PackageArch(args) => {
            run_package_arch(&root, &args)?;
        }
        XtaskCommand::PackageRelease { assets_dir } => {
            let dir = assets_dir.unwrap_or_else(|| root.join("dist").join("release-assets"));
            run_package_release(&root, &dir)?;
        }
        XtaskCommand::CheckWingetPr { release_tag } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("Failed to initialize Tokio runtime")?;
            rt.block_on(run_check_winget_pr(release_tag))?;
        }
        XtaskCommand::Dist {
            version,
            sync_bin,
            no_build,
        } => {
            run_local_dist(&root, version.as_deref(), sync_bin.as_deref(), no_build)?;
        }
    }
    Ok(())
}

struct GeneratedManifestsOutcome {
    clean_version: String,
    out_dir: PathBuf,
    arch_summary: String,
}

fn sha256_file_hex(path: &Path, uppercase: bool) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("Failed reading '{}'", path.display()))?;
    Ok(sha256_bytes_hex(&bytes, uppercase))
}

fn sha256_bytes_hex(bytes: &[u8], uppercase: bool) -> String {
    let digest = Sha256::digest(bytes);
    if uppercase {
        format!("{digest:X}")
    } else {
        format!("{digest:x}")
    }
}

fn is_valid_sha256_upper(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
}

fn validate_version_token(ver: &str) -> Result<()> {
    if ver.is_empty()
        || !ver
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!("Invalid version token '{ver}'");
    }
    Ok(())
}

fn read_root_cargo_version(root: &Path) -> Result<String> {
    let cargo_toml = fs::read_to_string(root.join("Cargo.toml"))
        .context("Failed reading workspace Cargo.toml")?;
    parse_package_version_from_toml(&cargo_toml)
        .ok_or_else(|| anyhow!("Could not parse [package] version from Cargo.toml"))
}

fn parse_package_version_from_toml(toml_text: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml_text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_package = t == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = t.strip_prefix("version") {
                let rest = rest.trim_start();
                if let Some(rest) = rest.strip_prefix('=') {
                    let val = rest.trim();
                    if val.len() >= 2 && val.starts_with('"') {
                        if let Some(end_idx) = val[1..].find('"') {
                            return Some(val[1..1 + end_idx].to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn generate_winget_manifests(
    root: &Path,
    args: &WingetManifestsArgs,
) -> Result<GeneratedManifestsOutcome> {
    let clean_ver = args.version.trim().trim_start_matches('v').to_string();
    validate_version_token(&clean_ver)?;

    let out_dir = match &args.out_dir {
        Some(p) if p.is_absolute() => p.clone(),
        Some(p) => root.join(p),
        None => root.join("packaging").join("winget"),
    };
    fs::create_dir_all(&out_dir)
        .with_context(|| format!("Failed creating '{}'", out_dir.display()))?;

    let x64_sha = match (&args.zip_path, &args.installer_sha256) {
        (Some(zp), _) => {
            let resolved = if zp.is_absolute() {
                zp.clone()
            } else {
                root.join(zp)
            };
            if !resolved.is_file() {
                bail!(
                    "Specified --zip-path does not exist: {}",
                    resolved.display()
                );
            }
            sha256_file_hex(&resolved, true)?
        }
        (None, Some(raw)) if !raw.trim().is_empty() => raw.trim().to_ascii_uppercase(),
        _ => bail!("Specify either an existing --zip-path or --installer-sha256."),
    };
    if !is_valid_sha256_upper(&x64_sha) {
        bail!("Invalid x64 SHA-256 hash: {x64_sha}");
    }

    let arm64_sha = match (&args.arm64_zip_path, &args.arm64_installer_sha256) {
        (Some(azp), _) => {
            let resolved = if azp.is_absolute() {
                azp.clone()
            } else {
                root.join(azp)
            };
            if !resolved.is_file() {
                bail!(
                    "Specified --arm64-zip-path does not exist: {}",
                    resolved.display()
                );
            }
            Some(sha256_file_hex(&resolved, true)?)
        }
        (None, Some(raw)) if !raw.trim().is_empty() => Some(raw.trim().to_ascii_uppercase()),
        _ => None,
    };
    if let Some(ref h) = arm64_sha {
        if !is_valid_sha256_upper(h) {
            bail!("Invalid arm64 SHA-256 hash: {h}");
        }
    }

    let release_date = match &args.release_date {
        Some(d) if !d.trim().is_empty() => d.trim().to_string(),
        _ => Utc::now().format("%Y-%m-%d").to_string(),
    };

    let pub_url = GH_PUBLISHER_URL;
    let repo_url = GH_REPO_URL;
    let support_url = format!("{GH_REPO_URL}/issues");
    let license_url = format!("{GH_REPO_URL}/blob/main/LICENSE");
    let notes_url = format!("{repo_url}/releases/tag/v{clean_ver}");
    let x64_url = match &args.installer_url {
        Some(u) if !u.trim().is_empty() => u.trim().to_string(),
        _ => format!(
            "{repo_url}/releases/download/v{clean_ver}/colab-windows-x86_64-v{clean_ver}.zip"
        ),
    };
    let arm64_url = match &args.arm64_installer_url {
        Some(u) if !u.trim().is_empty() => u.trim().to_string(),
        _ => format!(
            "{repo_url}/releases/download/v{clean_ver}/colab-windows-arm64-v{clean_ver}.zip"
        ),
    };

    let ver_yaml = format!(
        "# yaml-language-server: $schema={AKA_SCHEMA_HOST}/winget-manifest.version.{MANIFEST_VERSION}.schema.json\n\
         \n\
         PackageIdentifier: {PACKAGE_IDENTIFIER}\n\
         PackageVersion: {clean_ver}\n\
         DefaultLocale: en-US\n\
         ManifestType: version\n\
         ManifestVersion: {MANIFEST_VERSION}\n"
    );

    let locale_yaml = format!(
        "# yaml-language-server: $schema={AKA_SCHEMA_HOST}/winget-manifest.defaultLocale.{MANIFEST_VERSION}.schema.json\n\
         \n\
         PackageIdentifier: {PACKAGE_IDENTIFIER}\n\
         PackageVersion: {clean_ver}\n\
         PackageLocale: en-US\n\
         Publisher: dedsecorg\n\
         PublisherUrl: {pub_url}\n\
         PublisherSupportUrl: {support_url}\n\
         Author: dedsecorg\n\
         PackageName: Colab CLI\n\
         PackageUrl: {repo_url}\n\
         License: Apache-2.0\n\
         LicenseUrl: {license_url}\n\
         ShortDescription: Native Windows Google Colab CLI for GPU runtimes, SSH tunnels, scratchpad builds, and in-RAM LLM chat.\n\
         Moniker: colab\n\
         Tags:\n\
         \x20 - cli\n\
         \x20 - colab\n\
         \x20 - cuda\n\
         \x20 - google-colab\n\
         \x20 - gpu\n\
         \x20 - llm\n\
         \x20 - python\n\
         \x20 - ssh\n\
         ReleaseNotesUrl: {notes_url}\n\
         ManifestType: defaultLocale\n\
         ManifestVersion: {MANIFEST_VERSION}\n"
    );

    let mut inst_yaml = format!(
        "# yaml-language-server: $schema={AKA_SCHEMA_HOST}/winget-manifest.installer.{MANIFEST_VERSION}.schema.json\n\
         \n\
         PackageIdentifier: {PACKAGE_IDENTIFIER}\n\
         PackageVersion: {clean_ver}\n\
         InstallerLocale: en-US\n\
         InstallerType: zip\n\
         NestedInstallerType: portable\n\
         NestedInstallerFiles:\n\
         \x20 - RelativeFilePath: colab.exe\n\
         \x20   PortableCommandAlias: colab\n\
         UpgradeBehavior: install\n\
         Commands:\n\
         \x20 - colab\n\
         ReleaseDate: {release_date}\n\
         Installers:\n\
         \x20 - Architecture: x64\n\
         \x20   InstallerUrl: {x64_url}\n\
         \x20   InstallerSha256: {x64_sha}\n"
    );
    if let Some(ref arm_hash) = arm64_sha {
        inst_yaml.push_str(&format!(
            "  - Architecture: arm64\n\
             \x20   InstallerUrl: {arm64_url}\n\
             \x20   InstallerSha256: {arm_hash}\n"
        ));
    }
    inst_yaml.push_str(&format!(
        "ManifestType: installer\n\
         ManifestVersion: {MANIFEST_VERSION}\n"
    ));

    fs::write(out_dir.join(format!("{PACKAGE_IDENTIFIER}.yaml")), ver_yaml)?;
    fs::write(
        out_dir.join(format!("{PACKAGE_IDENTIFIER}.locale.en-US.yaml")),
        locale_yaml,
    )?;
    fs::write(
        out_dir.join(format!("{PACKAGE_IDENTIFIER}.installer.yaml")),
        inst_yaml,
    )?;

    let arch_summary = match arm64_sha {
        Some(arm_hash) => format!("x64={x64_sha}, arm64={arm_hash}"),
        None => format!("x64={x64_sha}"),
    };
    Ok(GeneratedManifestsOutcome {
        clean_version: clean_ver,
        out_dir,
        arch_summary,
    })
}

fn read_utf8_no_bom(path: &Path) -> Result<String> {
    let raw = fs::read(path).with_context(|| format!("Missing manifest '{}'", path.display()))?;
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        bail!(
            "Manifest '{}' contains a UTF-8 BOM (WinGet requires UTF-8 without BOM)",
            path.display()
        );
    }
    String::from_utf8(raw)
        .with_context(|| format!("Manifest '{}' is not valid UTF-8", path.display()))
}

fn verify_winget_dir(dir: &Path, require_dual_arch: bool) -> Result<String> {
    let ver_path = dir.join(format!("{PACKAGE_IDENTIFIER}.yaml"));
    let loc_path = dir.join(format!("{PACKAGE_IDENTIFIER}.locale.en-US.yaml"));
    let inst_path = dir.join(format!("{PACKAGE_IDENTIFIER}.installer.yaml"));

    let ver_yaml = read_utf8_no_bom(&ver_path)?;
    let loc_yaml = read_utf8_no_bom(&loc_path)?;
    let inst_yaml = read_utf8_no_bom(&inst_path)?;

    let ver_re =
        Regex::new(r"(?m)^PackageVersion:\s*([0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9._-]+)?)\s*$")?;
    let pkg_ver = ver_re
        .captures(&ver_yaml)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| {
            anyhow!(
                "Invalid or missing PackageVersion in '{}'",
                ver_path.display()
            )
        })?;

    let exact_ver_re = Regex::new(&format!(
        r"(?m)^PackageVersion:\s*{}\s*$",
        regex::escape(&pkg_ver)
    ))?;
    if !exact_ver_re.is_match(&loc_yaml) {
        bail!("Locale manifest PackageVersion mismatch against '{pkg_ver}'");
    }
    if !exact_ver_re.is_match(&inst_yaml) {
        bail!("Installer manifest PackageVersion mismatch against '{pkg_ver}'");
    }

    let id_re = Regex::new(&format!(
        r"(?m)^PackageIdentifier:\s*{}\s*$",
        regex::escape(PACKAGE_IDENTIFIER)
    ))?;
    let mver_re = Regex::new(&format!(
        r"(?m)^ManifestVersion:\s*{}\s*$",
        regex::escape(MANIFEST_VERSION)
    ))?;
    for (label, content) in [
        ("version", &ver_yaml),
        ("defaultLocale", &loc_yaml),
        ("installer", &inst_yaml),
    ] {
        if !id_re.is_match(content) {
            bail!("Missing or mismatched PackageIdentifier in {label} manifest");
        }
        if !mver_re.is_match(content) {
            bail!("Missing or mismatched ManifestVersion in {label} manifest");
        }
    }

    let x64_re = Regex::new(r"(?m)^\s*-\s*Architecture:\s*x64\s*$")?;
    let arm64_re = Regex::new(r"(?m)^\s*-\s*Architecture:\s*arm64\s*$")?;
    if !x64_re.is_match(&inst_yaml) {
        bail!("Installer manifest must declare x64 architecture");
    }
    if require_dual_arch && !arm64_re.is_match(&inst_yaml) {
        bail!("Installer manifest must declare both x64 and arm64 architectures");
    }

    let sha_re = Regex::new(r"(?m)^\s*InstallerSha256:\s*([0-9A-F]{64})\s*$")?;
    let sha_count = sha_re.captures_iter(&inst_yaml).count();
    let min_shas = if require_dual_arch { 2 } else { 1 };
    if sha_count < min_shas {
        bail!(
            "Installer manifest expected at least {min_shas} uppercase 64-hex SHA-256 digest(s), found {sha_count}"
        );
    }

    let https_prefix = concat!("https", "://");
    let url_re = Regex::new(&format!(
        r"(?m)^\s*InstallerUrl:\s*({}\S+)\s*$",
        regex::escape(https_prefix)
    ))?;
    let url_count = url_re.captures_iter(&inst_yaml).count();
    if url_count < min_shas {
        bail!(
            "Installer manifest expected at least {min_shas} HTTPS InstallerUrl entries, found {url_count}"
        );
    }

    Ok(pkg_ver)
}

fn run_winget_generator_smoke_test(root: &Path) -> Result<()> {
    let smoke_dir = tempfile::tempdir().context("Failed creating temporary smoke directory")?;
    let dummy_x64 = smoke_dir.path().join("dummy-x64.zip");
    let dummy_arm64 = smoke_dir.path().join("dummy-arm64.zip");
    let bytes_x64: Vec<u8> = (1u8..=64).collect();
    let bytes_arm64: Vec<u8> = (65u8..=128).collect();
    fs::write(&dummy_x64, &bytes_x64)?;
    fs::write(&dummy_arm64, &bytes_arm64)?;

    let args = WingetManifestsArgs {
        version: "0.0.0-ci".to_string(),
        zip_path: Some(dummy_x64),
        installer_sha256: None,
        arm64_zip_path: Some(dummy_arm64),
        arm64_installer_sha256: None,
        release_date: Some("2026-12-20".to_string()),
        installer_url: None,
        arm64_installer_url: None,
        out_dir: Some(smoke_dir.path().to_path_buf()),
    };
    generate_winget_manifests(root, &args)?;
    let ver = verify_winget_dir(smoke_dir.path(), true)?;
    if ver != "0.0.0-ci" {
        bail!("Unexpected smoke PackageVersion '{ver}'");
    }
    Ok(())
}

fn maybe_run_winget_cli_validate(manifest_dir: &Path) -> Result<()> {
    let probe = Command::new("winget").arg("--version").output();
    let Ok(out) = probe else {
        return Ok(());
    };
    if !out.status.success() {
        return Ok(());
    }
    let status = Command::new("winget")
        .args(["validate", "--manifest"])
        .arg(manifest_dir)
        .status()
        .context("Failed executing `winget validate`")?;
    if !status.success() {
        bail!(
            "`winget validate --manifest {}` exited with {}",
            manifest_dir.display(),
            status
        );
    }
    Ok(())
}

fn run_checked(cmd: &mut Command, context_label: &str) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("Failed spawning {context_label}"))?;
    if !status.success() {
        bail!("{context_label} failed with status {status}");
    }
    Ok(())
}

fn run_ci_audit(root: &Path) -> Result<()> {
    println!("[ci-audit] Auditing root Cargo.lock...");
    run_checked(
        Command::new("cargo").current_dir(root).arg("audit"),
        "cargo audit on root Cargo.lock",
    )?;
    Ok(())
}

fn run_smoke_binary(root: &Path, exe: &Path) -> Result<()> {
    if !exe.is_file() {
        bail!("Compiled binary not found at '{}'", exe.display());
    }
    let header = fs::read(exe).with_context(|| format!("Failed reading '{}'", exe.display()))?;
    if header.len() < 2 || &header[..2] != b"MZ" {
        bail!(
            "Binary '{}' does not carry a valid Windows MZ PE header",
            exe.display()
        );
    }
    let expected_ver = read_root_cargo_version(root)?;

    let ver_out = Command::new(exe)
        .arg("version")
        .output()
        .context("Failed executing `colab version`")?;
    if !ver_out.status.success() {
        bail!("`colab version` failed with {}", ver_out.status);
    }
    let ver_text = String::from_utf8_lossy(&ver_out.stdout);
    println!("{}", ver_text.trim());

    for doc_cmd in ["readme", "README", "skill", "SKILL"] {
        let out = Command::new(exe)
            .arg(doc_cmd)
            .output()
            .with_context(|| format!("Failed executing `colab {doc_cmd}`"))?;
        if !out.status.success() || out.stdout.is_empty() {
            bail!("Documentation command failed or returned empty output: {doc_cmd}");
        }
    }

    let comp_out = Command::new(exe)
        .args(["completions", "powershell"])
        .output()
        .context("Failed executing `colab completions powershell`")?;
    if !comp_out.status.success() || comp_out.stdout.is_empty() {
        bail!("Shell completions command failed");
    }

    let status_out = Command::new(exe)
        .args(["update", "status", "--json"])
        .output()
        .context("Failed executing `colab update status --json`")?;
    if !status_out.status.success() {
        bail!(
            "`colab update status --json` failed with {}",
            status_out.status
        );
    }
    let status_json: Value = serde_json::from_slice(&status_out.stdout)
        .context("Failed parsing `colab update status --json` output")?;
    let reported_ver = status_json
        .get("current_version")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing `current_version` in `colab update status --json`"))?;
    if reported_ver != expected_ver {
        bail!(
            "`colab update status --json` current_version '{reported_ver}' != Cargo.toml '{expected_ver}'"
        );
    }
    println!(
        "[smoke] Verified '{}' (v{reported_ver}, {} bytes).",
        exe.display(),
        header.len()
    );
    Ok(())
}

fn resolve_archive_label(
    ref_type_override: Option<String>,
    release_tag_override: Option<String>,
    sha_override: Option<String>,
) -> Result<(String, bool)> {
    let ref_type = ref_type_override
        .or_else(|| env::var("GITHUB_REF_TYPE").ok())
        .unwrap_or_default();
    let is_tag = ref_type.eq_ignore_ascii_case("tag");
    let label = if is_tag {
        release_tag_override
            .or_else(|| env::var("RELEASE_TAG").ok())
            .or_else(|| env::var("GITHUB_REF_NAME").ok())
            .unwrap_or_default()
    } else {
        let sha = sha_override
            .or_else(|| env::var("GITHUB_SHA").ok())
            .unwrap_or_else(|| "local".to_string());
        sha.chars().take(12).collect()
    };
    let label_re = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")?;
    if !label_re.is_match(&label) {
        bail!("Unsupported release archive label '{label}'");
    }
    Ok((label, is_tag))
}

fn run_package_arch(root: &Path, args: &PackageArchArgs) -> Result<()> {
    let arch = args.arch.as_str();
    let standalone_exe = args.standalone_exe.as_str();
    let cargo_version = read_root_cargo_version(root)?;
    let (archive_label, is_tag) = resolve_archive_label(
        args.ref_type.clone(),
        args.release_tag.clone(),
        args.sha.clone(),
    )?;
    if is_tag {
        if let Some(tag_ver) = archive_label.strip_prefix('v') {
            if tag_ver != cargo_version {
                bail!(
                    "Release tag '{archive_label}' does not match Cargo.toml version '{cargo_version}'"
                );
            }
        }
    }

    let built_exe = root
        .join("target")
        .join(&args.target)
        .join("release")
        .join("colab.exe");
    if !built_exe.is_file() {
        bail!(
            "Built release executable not found at '{}'",
            built_exe.display()
        );
    }

    let assets_dir = match &args.out_dir {
        Some(p) if p.is_absolute() => p.clone(),
        Some(p) => root.join(p),
        None => root.join("dist").join("release-assets"),
    };
    let pkg_dir = root.join("dist").join("package");
    if pkg_dir.exists() {
        fs::remove_dir_all(&pkg_dir)?;
    }
    fs::create_dir_all(&pkg_dir)?;
    fs::create_dir_all(&assets_dir)?;

    let staged_exe = pkg_dir.join("colab.exe");
    fs::copy(&built_exe, &staged_exe)?;
    let mut zip_entries: Vec<(String, PathBuf)> = vec![("colab.exe".to_string(), staged_exe)];
    for doc in REPO_FILES_IN_ZIP {
        let src = root.join(doc);
        let dst = pkg_dir.join(doc);
        fs::copy(&src, &dst)
            .with_context(|| format!("Missing required package file '{}'", src.display()))?;
        zip_entries.push(((*doc).to_string(), dst));
    }

    let zip_path = assets_dir.join(format!("colab-windows-{arch}-{archive_label}.zip"));
    write_zip_archive(&zip_path, &zip_entries)?;

    let standalone_path = assets_dir.join(standalone_exe);
    fs::copy(&built_exe, &standalone_path)?;
    let exe_hash = sha256_file_hex(&standalone_path, false)?;
    let sha_file = assets_dir.join(format!("{standalone_exe}.sha256"));
    fs::write(&sha_file, format!("{exe_hash}  {standalone_exe}\n"))?;

    println!(
        "[package-arch] Packaged {arch} ({archive_label}): zip='{}', standalone='{}' (sha256={exe_hash})",
        zip_path.display(),
        standalone_path.display()
    );
    Ok(())
}

fn run_package_release(root: &Path, assets_dir: &Path) -> Result<()> {
    let cargo_version = read_root_cargo_version(root)?;
    let (archive_label, is_tag) = resolve_archive_label(None, None, None)?;
    let assets_dir = if assets_dir.is_absolute() {
        assets_dir.to_path_buf()
    } else {
        root.join(assets_dir)
    };

    let x64_zip = assets_dir.join(format!("colab-windows-x86_64-{archive_label}.zip"));
    let arm64_zip = assets_dir.join(format!("colab-windows-arm64-{archive_label}.zip"));
    for req in [
        x64_zip.clone(),
        arm64_zip.clone(),
        assets_dir.join("colab.exe"),
        assets_dir.join("colab.exe.sha256"),
        assets_dir.join("colab-arm64.exe"),
        assets_dir.join("colab-arm64.exe.sha256"),
    ] {
        if !req.is_file() {
            bail!("Missing required release asset: {}", req.display());
        }
    }

    if is_tag && archive_label.starts_with('v') {
        let pkg_version = archive_label.trim_start_matches('v').to_string();
        let winget_out = root.join("dist").join("winget");
        if winget_out.exists() {
            fs::remove_dir_all(&winget_out)?;
        }
        let args = WingetManifestsArgs {
            version: pkg_version,
            zip_path: Some(x64_zip),
            installer_sha256: None,
            arm64_zip_path: Some(arm64_zip),
            arm64_installer_sha256: None,
            release_date: None,
            installer_url: None,
            arm64_installer_url: None,
            out_dir: Some(winget_out.clone()),
        };
        let out = generate_winget_manifests(root, &args)?;
        verify_winget_dir(&winget_out, true)?;
        for entry in fs::read_dir(&winget_out)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("yaml") {
                if let Some(name) = path.file_name() {
                    fs::copy(&path, assets_dir.join(name))?;
                }
            }
        }
        println!(
            "[package-release] Emitted dual-arch WinGet manifests for v{} ({}).",
            out.clean_version, out.arch_summary
        );
    } else {
        println!(
            "[ci] Non-tag build ({archive_label}): smoke-testing dual-arch WinGet generator without emitting release WinGet manifests."
        );
        let run_id = env::var("GITHUB_RUN_ID").unwrap_or_else(|_| "0".to_string());
        let run_url = format!("{GH_REPO_URL}/actions/runs/{run_id}");
        let smoke_dir = tempfile::tempdir()?;
        let args = WingetManifestsArgs {
            version: format!("{cargo_version}-ci"),
            zip_path: Some(x64_zip),
            installer_sha256: None,
            arm64_zip_path: Some(arm64_zip),
            arm64_installer_sha256: None,
            release_date: None,
            installer_url: Some(format!("{run_url}#x86_64")),
            arm64_installer_url: Some(format!("{run_url}#arm64")),
            out_dir: Some(smoke_dir.path().to_path_buf()),
        };
        generate_winget_manifests(root, &args)?;
        verify_winget_dir(smoke_dir.path(), true)?;
        println!("[ci] Dual-architecture WinGet smoke check passed.");
    }
    Ok(())
}

fn write_github_output(key: &str, value: &str) -> Result<()> {
    if let Ok(path) = env::var("GITHUB_OUTPUT") {
        if !path.trim().is_empty() {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .with_context(|| format!("Failed opening GITHUB_OUTPUT at '{path}'"))?;
            writeln!(f, "{key}={value}")?;
        }
    }
    Ok(())
}

async fn run_check_winget_pr(release_tag_override: Option<String>) -> Result<()> {
    let token = env::var("WINGET_TOKEN").unwrap_or_default();
    if token.trim().is_empty() {
        println!("[winget] WINGET_TOKEN is not set; skipping microsoft/winget-pkgs probe.");
        write_github_output("should_submit", "false")?;
        return Ok(());
    }
    let raw_tag = release_tag_override
        .or_else(|| env::var("RELEASE_TAG").ok())
        .unwrap_or_default();
    let pkg_version = raw_tag.trim().trim_start_matches('v');
    if pkg_version.is_empty() {
        bail!("RELEASE_TAG is required for `check-winget-pr`");
    }

    let http = reqwest::Client::builder()
        .user_agent("colab-cli-rs-release")
        .build()
        .context("Failed building HTTPS client")?;

    let contents_url = format!(
        "{GH_API_BASE}/repos/microsoft/winget-pkgs/contents/manifests/d/dedsecorg/ColabCli"
    );
    let resp = http
        .get(&contents_url)
        .bearer_auth(&token)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("Failed querying microsoft/winget-pkgs contents API")?;
    let code = resp.status().as_u16();
    if code == 404 {
        println!(
            "[winget] Initial package PR not yet merged in microsoft/winget-pkgs (HTTP 404); skipping automated winget-releaser update."
        );
        write_github_output("should_submit", "false")?;
        return Ok(());
    } else if code != 200 {
        let body = resp.text().await.unwrap_or_default();
        bail!("Unexpected HTTP {code} checking microsoft/winget-pkgs: {body}");
    }

    let q_raw =
        format!("repo:microsoft/winget-pkgs is:pr is:open {PACKAGE_IDENTIFIER} {pkg_version}");
    let search_url = format!(
        "{GH_API_BASE}/search/issues?q={}",
        urlencoding::encode(&q_raw)
    );
    let s_resp = http
        .get(&search_url)
        .bearer_auth(&token)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("Failed querying GitHub issues search API")?;
    if s_resp.status().as_u16() == 200 {
        let s_json: Value = s_resp.json().await.unwrap_or(Value::Null);
        let total = s_json
            .get("total_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if total > 0 {
            let pr_url = s_json
                .get("items")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|it| it.get("html_url"))
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            println!(
                "[winget] Open PR already exists for {PACKAGE_IDENTIFIER} {pkg_version} ({pr_url}); skipping duplicate submission."
            );
            write_github_output("should_submit", "false")?;
            return Ok(());
        }
    }

    println!(
        "[winget] {PACKAGE_IDENTIFIER} found on default branch and no open PR for {pkg_version}; ready to submit."
    );
    write_github_output("should_submit", "true")?;
    Ok(())
}

fn safe_sync_binary(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let prev = dst.with_extension("prev.exe");
    let _ = fs::remove_file(&prev);
    if fs::copy(src, dst).is_err() {
        if dst.exists() {
            let _ = fs::rename(dst, &prev);
        }
        fs::copy(src, dst).with_context(|| {
            format!(
                "Failed syncing '{}' -> '{}' even after NTFS .prev.exe rename",
                src.display(),
                dst.display()
            )
        })?;
    }
    Ok(())
}

fn run_local_dist(
    root: &Path,
    version_override: Option<&str>,
    sync_bin: Option<&Path>,
    no_build: bool,
) -> Result<()> {
    let raw_ver = match version_override {
        Some(v) if !v.trim().is_empty() => v.trim().trim_start_matches('v').to_string(),
        _ => read_root_cargo_version(root)?,
    };
    validate_version_token(&raw_ver)?;

    let built_exe = root.join("target").join("release").join("colab.exe");
    if !no_build {
        let prev_target = built_exe.with_extension("prev.exe");
        let _ = fs::remove_file(&prev_target);
        run_checked(
            Command::new("cargo")
                .current_dir(root)
                .args(["build", "--release"]),
            "cargo build --release",
        )?;
    }
    if !built_exe.is_file() {
        bail!("Release binary not found at '{}'", built_exe.display());
    }

    if let Some(dst) = sync_bin {
        if let Err(err) = safe_sync_binary(&built_exe, dst) {
            eprintln!("[dist] Warning: {err}");
        }
    }

    let dist_dir = root.join("dist");
    let pkg_dir = dist_dir.join("package");
    let dist_winget = dist_dir.join("winget");
    if pkg_dir.exists() {
        fs::remove_dir_all(&pkg_dir)?;
    }
    if dist_winget.exists() {
        fs::remove_dir_all(&dist_winget)?;
    }
    fs::create_dir_all(&pkg_dir)?;
    fs::create_dir_all(&dist_winget)?;

    let staged_exe = pkg_dir.join("colab.exe");
    fs::copy(&built_exe, &staged_exe)?;
    let mut zip_entries: Vec<(String, PathBuf)> =
        vec![("colab.exe".to_string(), staged_exe.clone())];
    for doc in REPO_FILES_IN_ZIP {
        let src = root.join(doc);
        let dst = pkg_dir.join(doc);
        fs::copy(&src, &dst)
            .with_context(|| format!("Missing required package file '{}'", src.display()))?;
        zip_entries.push(((*doc).to_string(), dst));
    }

    let zip_path = dist_dir.join(format!("colab-windows-x86_64-v{raw_ver}.zip"));
    if zip_path.exists() {
        fs::remove_file(&zip_path)?;
    }
    write_zip_archive(&zip_path, &zip_entries)?;

    let exe_hash = sha256_file_hex(&staged_exe, false)?;
    fs::write(
        dist_dir.join("colab.exe.sha256"),
        format!("{exe_hash}  colab.exe\n"),
    )?;

    let gen_args = WingetManifestsArgs {
        version: raw_ver.clone(),
        zip_path: Some(zip_path.clone()),
        installer_sha256: None,
        arm64_zip_path: None,
        arm64_installer_sha256: None,
        release_date: None,
        installer_url: None,
        arm64_installer_url: None,
        out_dir: Some(dist_winget.clone()),
    };
    generate_winget_manifests(root, &gen_args)?;
    verify_winget_dir(&dist_winget, false)?;

    let repo_winget = root.join("packaging").join("winget");
    if repo_winget.is_dir() {
        verify_winget_dir(&repo_winget, true)?;
        maybe_run_winget_cli_validate(&repo_winget)?;
    }
    maybe_run_winget_cli_validate(&dist_winget)?;

    let zip_hash = sha256_file_hex(&zip_path, true)?;
    println!("[dist] Packaged v{raw_ver}: exe={exe_hash} zip={zip_hash}");
    Ok(())
}

/// IEEE 802.3 CRC-32 used by PKZIP local and central file headers.
fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn current_dos_datetime() -> (u16, u16) {
    let now = Utc::now();
    let year = (now.year().clamp(1980, 2107) - 1980) as u16;
    let dos_date = (year << 9) | ((now.month() as u16) << 5) | (now.day() as u16);
    let dos_time =
        ((now.hour() as u16) << 11) | ((now.minute() as u16) << 5) | ((now.second() / 2) as u16);
    (dos_time, dos_date)
}

/// Pure-Rust PKZIP Deflate writer (APPNOTE 2.0, UTF-8 filenames, zero external archiver subprocess).
fn write_zip_archive(zip_path: &Path, files: &[(String, PathBuf)]) -> Result<()> {
    struct CdRecord {
        name: Vec<u8>,
        crc32: u32,
        comp_size: u32,
        uncomp_size: u32,
        dos_time: u16,
        dos_date: u16,
        local_header_offset: u32,
    }

    let (dos_time, dos_date) = current_dos_datetime();
    let mut archive: Vec<u8> = Vec::new();
    let mut cd_records: Vec<CdRecord> = Vec::with_capacity(files.len());

    for (entry_name, src_path) in files {
        let normalized_name = entry_name.replace('\\', "/");
        if normalized_name.is_empty()
            || normalized_name.starts_with('/')
            || normalized_name.contains("..")
        {
            bail!("Refusing unsafe ZIP entry name '{normalized_name}'");
        }
        let raw = fs::read(src_path)
            .with_context(|| format!("Failed reading ZIP input '{}'", src_path.display()))?;
        let uncomp_size = u32::try_from(raw.len()).map_err(|_| {
            anyhow!(
                "ZIP input '{}' exceeds 4 GiB PKZIP32 limit",
                src_path.display()
            )
        })?;
        let crc32 = crc32_ieee(&raw);

        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&raw)?;
        let compressed = encoder.finish()?;
        let comp_size = u32::try_from(compressed.len())?;

        let local_header_offset = u32::try_from(archive.len())?;
        let name_bytes = normalized_name.into_bytes();
        let name_len = u16::try_from(name_bytes.len())?;

        // Local file header (0x04034b50)
        archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        archive.extend_from_slice(&0x0800u16.to_le_bytes()); // bit 11: UTF-8 filename
        archive.extend_from_slice(&8u16.to_le_bytes()); // method 8: Deflate
        archive.extend_from_slice(&dos_time.to_le_bytes());
        archive.extend_from_slice(&dos_date.to_le_bytes());
        archive.extend_from_slice(&crc32.to_le_bytes());
        archive.extend_from_slice(&comp_size.to_le_bytes());
        archive.extend_from_slice(&uncomp_size.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra len
        archive.extend_from_slice(&name_bytes);
        archive.extend_from_slice(&compressed);

        cd_records.push(CdRecord {
            name: name_bytes,
            crc32,
            comp_size,
            uncomp_size,
            dos_time,
            dos_date,
            local_header_offset,
        });
    }

    let cd_offset = u32::try_from(archive.len())?;
    for rec in &cd_records {
        let name_len = u16::try_from(rec.name.len())?;
        // Central directory file header (0x02014b50)
        archive.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes()); // version made by
        archive.extend_from_slice(&20u16.to_le_bytes()); // version needed
        archive.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8
        archive.extend_from_slice(&8u16.to_le_bytes()); // Deflate
        archive.extend_from_slice(&rec.dos_time.to_le_bytes());
        archive.extend_from_slice(&rec.dos_date.to_le_bytes());
        archive.extend_from_slice(&rec.crc32.to_le_bytes());
        archive.extend_from_slice(&rec.comp_size.to_le_bytes());
        archive.extend_from_slice(&rec.uncomp_size.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra len
        archive.extend_from_slice(&0u16.to_le_bytes()); // comment len
        archive.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        archive.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        archive.extend_from_slice(&0x20u32.to_le_bytes()); // external attrs (ARCHIVE)
        archive.extend_from_slice(&rec.local_header_offset.to_le_bytes());
        archive.extend_from_slice(&rec.name);
    }

    let cd_size = u32::try_from(archive.len())? - cd_offset;
    let count = u16::try_from(cd_records.len())?;

    // End of central directory record (0x06054b50)
    archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // disk number
    archive.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // comment len

    fs::write(zip_path, archive)
        .with_context(|| format!("Failed writing ZIP archive '{}'", zip_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::DeflateDecoder;
    use std::io::Read;

    #[test]
    fn crc32_ieee_matches_standard_check_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn pure_rust_zip_writer_roundtrips_deflate_entries_and_headers() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("colab.exe");
        let f2 = dir.path().join("README.md");
        let p1 = b"MZ\x90\x00-simulated-pe-binary-payload-repeating-repeating-repeating";
        let p2 = b"# Colab CLI\nPure-Rust packaging verification.\n";
        fs::write(&f1, p1).unwrap();
        fs::write(&f2, p2).unwrap();

        let zip_path = dir.path().join("out.zip");
        write_zip_archive(
            &zip_path,
            &[("colab.exe".to_string(), f1), ("README.md".to_string(), f2)],
        )
        .unwrap();

        let raw_zip = fs::read(&zip_path).unwrap();
        assert!(raw_zip.len() > 22);
        let eocd_pos = raw_zip.len() - 22;
        assert_eq!(
            u32::from_le_bytes(raw_zip[eocd_pos..eocd_pos + 4].try_into().unwrap()),
            0x0605_4b50
        );
        let entry_count =
            u16::from_le_bytes(raw_zip[eocd_pos + 10..eocd_pos + 12].try_into().unwrap());
        assert_eq!(entry_count, 2);

        let mut cursor = 0usize;
        let expected: &[(&str, &[u8])] = &[("colab.exe", p1), ("README.md", p2)];
        for &(exp_name, exp_bytes) in expected {
            assert_eq!(
                u32::from_le_bytes(raw_zip[cursor..cursor + 4].try_into().unwrap()),
                0x0403_4b50
            );
            let method = u16::from_le_bytes(raw_zip[cursor + 8..cursor + 10].try_into().unwrap());
            assert_eq!(method, 8);
            let crc = u32::from_le_bytes(raw_zip[cursor + 14..cursor + 18].try_into().unwrap());
            let comp_len =
                u32::from_le_bytes(raw_zip[cursor + 18..cursor + 22].try_into().unwrap()) as usize;
            let uncomp_len =
                u32::from_le_bytes(raw_zip[cursor + 22..cursor + 26].try_into().unwrap()) as usize;
            let name_len =
                u16::from_le_bytes(raw_zip[cursor + 26..cursor + 28].try_into().unwrap()) as usize;
            let name = std::str::from_utf8(&raw_zip[cursor + 30..cursor + 30 + name_len]).unwrap();
            assert_eq!(name, exp_name);
            let comp_slice = &raw_zip[cursor + 30 + name_len..cursor + 30 + name_len + comp_len];
            let mut inflated = Vec::new();
            DeflateDecoder::new(comp_slice)
                .read_to_end(&mut inflated)
                .unwrap();
            assert_eq!(inflated.len(), uncomp_len);
            assert_eq!(inflated, exp_bytes);
            assert_eq!(crc32_ieee(&inflated), crc);
            cursor += 30 + name_len + comp_len;
        }
    }

    #[test]
    fn winget_manifest_generator_matches_committed_v061_schema_byte_for_byte() {
        let root = workspace_root();
        let committed_dir = root.join("packaging").join("winget");
        let ver_orig = read_utf8_no_bom(&committed_dir.join("dedsecorg.ColabCli.yaml")).unwrap();
        let loc_orig =
            read_utf8_no_bom(&committed_dir.join("dedsecorg.ColabCli.locale.en-US.yaml")).unwrap();
        let inst_orig =
            read_utf8_no_bom(&committed_dir.join("dedsecorg.ColabCli.installer.yaml")).unwrap();

        let ver = verify_winget_dir(&committed_dir, true).unwrap();
        let date_re = Regex::new(r"(?m)^ReleaseDate:\s*(\d{4}-\d{2}-\d{2})\s*$").unwrap();
        let sha_re = Regex::new(r"(?m)^\s*InstallerSha256:\s*([0-9A-F]{64})\s*$").unwrap();

        let rel_date = date_re
            .captures(&inst_orig)
            .unwrap()
            .get(1)
            .unwrap()
            .as_str()
            .to_string();
        let shas: Vec<String> = sha_re
            .captures_iter(&inst_orig)
            .map(|c| c.get(1).unwrap().as_str().to_string())
            .collect();
        assert_eq!(shas.len(), 2);

        let out_dir = tempfile::tempdir().unwrap();
        let args = WingetManifestsArgs {
            version: format!("v{ver}"),
            zip_path: None,
            installer_sha256: Some(shas[0].clone()),
            arm64_zip_path: None,
            arm64_installer_sha256: Some(shas[1].clone()),
            release_date: Some(rel_date),
            installer_url: None,
            arm64_installer_url: None,
            out_dir: Some(out_dir.path().to_path_buf()),
        };
        generate_winget_manifests(&root, &args).unwrap();

        assert_eq!(
            read_utf8_no_bom(&out_dir.path().join("dedsecorg.ColabCli.yaml")).unwrap(),
            ver_orig
        );
        assert_eq!(
            read_utf8_no_bom(&out_dir.path().join("dedsecorg.ColabCli.locale.en-US.yaml")).unwrap(),
            loc_orig
        );
        assert_eq!(
            read_utf8_no_bom(&out_dir.path().join("dedsecorg.ColabCli.installer.yaml")).unwrap(),
            inst_orig
        );
    }
}
