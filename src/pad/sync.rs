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

pub fn is_ignored_sync_dir(name: &str) -> bool {
    IGNORED_SYNC_DIRS
        .iter()
        .any(|d| d.eq_ignore_ascii_case(name))
}

pub fn collect_local_sync_files(
    root: &Path,
    max_total_bytes: u64,
) -> Result<Vec<(String, PathBuf, u64)>> {
    if !root.exists() {
        bail!("Local path '{}' does not exist.", root.display());
    }
    if root.is_file() {
        let len = root.metadata()?.len();
        if len > max_total_bytes {
            bail!(
                "File '{}' ({len} B) exceeds sync budget ({max_total_bytes} B).",
                root.display()
            );
        }
        let fname = root
            .file_name()
            .ok_or_else(|| anyhow!("Invalid file name"))?
            .to_string_lossy()
            .to_string();
        return Ok(vec![(fname, root.to_path_buf(), len)]);
    }

    let mut out = Vec::new();
    let mut acc_bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if ft.is_dir() {
                if !is_ignored_sync_dir(&name) {
                    stack.push(path);
                }
            } else if ft.is_file() {
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if len > 16 * 1024 * 1024 || acc_bytes + len > max_total_bytes {
                    continue;
                }
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(os) => Some(os.to_string_lossy().to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                if !rel.is_empty() {
                    acc_bytes += len;
                    out.push((rel, path, len));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub async fn push_files_to_pad(
    transport: &PadTransport,
    workspace_root: &Path,
    local_arg: Option<&str>,
    remote_sub: Option<&str>,
) -> Result<(usize, u64, String)> {
    let src_path = match local_arg {
        Some(p) => {
            let pb = PathBuf::from(p);
            if pb.is_absolute() {
                pb
            } else {
                workspace_root.join(pb)
            }
        }
        None => workspace_root.join(LOCAL_PAD_DEFAULT_DIR),
    };
    let files = collect_local_sync_files(&src_path, PAD_SYNC_MAX_BYTES)?;
    if files.is_empty() {
        bail!("No syncable files found in '{}'.", src_path.display());
    }

    let sub = match remote_sub {
        Some(r) => validate_safe_rel_path(r)?,
        None => String::new(),
    };
    let remote_dest = if sub.is_empty() {
        REMOTE_PAD_WORK.to_string()
    } else {
        format!("{REMOTE_PAD_WORK}/{sub}")
    };

    let mut total_bytes = 0u64;
    let mut raw_files: Vec<(String, Vec<u8>, bool)> = Vec::with_capacity(files.len());
    for (rel, full, len) in &files {
        let raw = fs::read(full)?;
        total_bytes += *len;
        let is_exe = rel.ends_with(".sh");
        raw_files.push((rel.clone(), raw, is_exe));
    }
    let tar_refs: Vec<(&str, &[u8], bool)> = raw_files
        .iter()
        .map(|(rel, bytes, is_exe)| (rel.as_str(), bytes.as_slice(), *is_exe))
        .collect();
    let tar_payload = build_ustar_tar_in_ram(&tar_refs)?;
    let q_dest = shell_single_quote(&remote_dest);
    let unpack_cmd =
        format!("mkdir -p {q_dest} && tar --no-same-owner --no-same-permissions -xf - -C {q_dest}");

    let out = transport
        .exec_bash_captured(&unpack_cmd, Some(&tar_payload), 120)
        .await?;
    if out.code != 0 {
        bail!("Push to remote scratchpad failed: {}", out.stderr.trim());
    }
    Ok((files.len(), total_bytes, remote_dest))
}

const PAD_PULL_BUDGET_BYTES: usize = 48 * 1024 * 1024;
const PAD_PULL_MAX_BIN_BYTES: usize = 24 * 1024 * 1024;
const PAD_PULL_MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

const PAD_PULL_SKIP_EXTS: &[&str] = &[
    ".pdb", ".ilk", ".obj", ".o", ".rlib", ".rmeta", ".d", ".pyc", ".a.tmp",
];

const PAD_TARGET_ARTIFACT_SUBDIRS: &[&str] = &[
    "release",
    "debug",
    "x86_64-pc-windows-gnu/release",
    "x86_64-pc-windows-gnu/debug",
    "aarch64-pc-windows-gnullvm/release",
    "aarch64-pc-windows-gnullvm/debug",
];

fn write_ustar_octal(dst: &mut [u8], val: u64, digits: usize) {
    let formatted = format!("{val:0digits$o}\0");
    let bytes = formatted.as_bytes();
    let copy_len = bytes.len().min(dst.len());
    dst[..copy_len].copy_from_slice(&bytes[..copy_len]);
}

fn write_ustar_header_block(
    out: &mut Vec<u8>,
    name_bytes: &[u8],
    mode: u32,
    size: u64,
    mtime: u64,
    typeflag: u8,
) {
    let mut hdr = [0u8; 512];
    let nlen = name_bytes.len().min(100);
    hdr[..nlen].copy_from_slice(&name_bytes[..nlen]);
    write_ustar_octal(&mut hdr[100..108], u64::from(mode & 0o7777), 7);
    write_ustar_octal(&mut hdr[108..116], 0, 7);
    write_ustar_octal(&mut hdr[116..124], 0, 7);
    write_ustar_octal(&mut hdr[124..136], size, 11);
    write_ustar_octal(&mut hdr[136..148], mtime, 11);
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk.as_bytes());
    out.extend_from_slice(&hdr);
}

fn pad_tar_512(out: &mut Vec<u8>, data_len: usize) {
    let rem = data_len % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
}

pub fn build_ustar_tar_in_ram(entries: &[(&str, &[u8], bool)]) -> Result<Vec<u8>> {
    let mtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);
    let approx_cap = entries
        .iter()
        .map(|(_, b, _)| 1024 + b.len())
        .sum::<usize>()
        + 1024;
    let mut out = Vec::with_capacity(approx_cap);

    for &(rel_raw, data, is_exe) in entries {
        let clean_rel = validate_safe_rel_path(rel_raw)?;
        if clean_rel.is_empty() {
            bail!("Refusing empty relative path in tar builder");
        }
        let path_bytes = clean_rel.as_bytes();
        if path_bytes.len() > 99 {
            let mut long_payload = Vec::with_capacity(path_bytes.len() + 1);
            long_payload.extend_from_slice(path_bytes);
            long_payload.push(0);
            write_ustar_header_block(
                &mut out,
                b"././@LongLink",
                0o644,
                long_payload.len() as u64,
                mtime,
                b'L',
            );
            out.extend_from_slice(&long_payload);
            pad_tar_512(&mut out, long_payload.len());
        }
        let short_len = path_bytes.len().min(99);
        let mode = if is_exe { 0o755 } else { 0o644 };
        write_ustar_header_block(
            &mut out,
            &path_bytes[..short_len],
            mode,
            data.len() as u64,
            mtime,
            b'0',
        );
        out.extend_from_slice(data);
        pad_tar_512(&mut out, data.len());
    }

    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn parse_tar_numeric(field: &[u8]) -> Result<u64> {
    if let Some(&first) = field.first() {
        if (first & 0x80) != 0 {
            let mut acc: u64 = u64::from(first & 0x7f);
            for &b in &field[1..] {
                acc = acc
                    .checked_shl(8)
                    .and_then(|v| v.checked_add(u64::from(b)))
                    .ok_or_else(|| anyhow!("TAR base-256 numeric field overflow"))?;
            }
            return Ok(acc);
        }
    }
    let trimmed_bytes = field
        .iter()
        .copied()
        .skip_while(|&b| b == b' ' || b == 0)
        .take_while(|&b| b != 0 && b != b' ')
        .collect::<Vec<u8>>();
    if trimmed_bytes.is_empty() {
        return Ok(0);
    }
    let s = std::str::from_utf8(&trimmed_bytes).context("Invalid ASCII in TAR octal field")?;
    u64::from_str_radix(s, 8).with_context(|| format!("Invalid TAR octal number '{s}'"))
}

fn parse_pax_path_override(pax_data: &[u8]) -> Option<String> {
    let mut rest = pax_data;
    while !rest.is_empty() {
        let sp_idx = rest.iter().position(|&b| b == b' ')?;
        let len_str = std::str::from_utf8(&rest[..sp_idx]).ok()?;
        let rec_len: usize = len_str.parse().ok()?;
        if rec_len == 0 || rec_len > rest.len() || rec_len <= sp_idx + 1 {
            break;
        }
        let record = &rest[sp_idx + 1..rec_len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(val) = record.strip_prefix(b"path=") {
            return Some(String::from_utf8_lossy(val).to_string());
        }
        rest = &rest[rec_len..];
    }
    None
}

pub fn parse_ustar_tar_in_ram(tar_bytes: &[u8]) -> Result<Vec<(String, Vec<u8>, u32)>> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut pending_long_name: Option<String> = None;
    let mut pending_pax_path: Option<String> = None;

    while offset + 512 <= tar_bytes.len() {
        let hdr = &tar_bytes[offset..offset + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }

        let expected_chk = parse_tar_numeric(&hdr[148..156])?;
        let mut unsigned_sum: u64 = 0;
        let mut signed_sum: i64 = 0;
        for (idx, &b) in hdr.iter().enumerate() {
            let eff = if (148..156).contains(&idx) { b' ' } else { b };
            unsigned_sum += u64::from(eff);
            signed_sum += i64::from(eff as i8);
        }
        if expected_chk != unsigned_sum && u64::try_from(signed_sum).ok() != Some(expected_chk) {
            bail!("Invalid TAR header checksum at byte offset {offset}");
        }

        let size = usize::try_from(parse_tar_numeric(&hdr[124..136])?)
            .context("TAR entry size exceeds host usize")?;
        let data_start = offset + 512;
        let data_end = data_start
            .checked_add(size)
            .ok_or_else(|| anyhow!("TAR entry data bounds overflow"))?;
        if data_end > tar_bytes.len() {
            bail!("Truncated TAR archive entry at offset {offset} (need {size} bytes)");
        }
        let padded_size = size
            .checked_add(511)
            .map(|n| n & !511)
            .ok_or_else(|| anyhow!("TAR padded block size overflow"))?;
        offset = data_start
            .checked_add(padded_size)
            .ok_or_else(|| anyhow!("TAR stream offset overflow"))?;

        let typeflag = hdr[156];
        match typeflag {
            b'L' => {
                let mut raw = &tar_bytes[data_start..data_end];
                while let Some((&0, head)) = raw.split_last() {
                    raw = head;
                }
                pending_long_name = Some(String::from_utf8_lossy(raw).to_string());
            }
            b'x' => {
                if let Some(p) = parse_pax_path_override(&tar_bytes[data_start..data_end]) {
                    pending_pax_path = Some(p);
                }
            }
            b'0' | 0 => {
                let raw_path = if let Some(pax) = pending_pax_path.take() {
                    pending_long_name = None;
                    pax
                } else if let Some(long_n) = pending_long_name.take() {
                    long_n
                } else {
                    let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
                    let name = String::from_utf8_lossy(&hdr[..name_end]);
                    let is_ustar = &hdr[257..262] == b"ustar";
                    if is_ustar {
                        let pref_end = hdr[345..500].iter().position(|&b| b == 0).unwrap_or(155);
                        let pref = String::from_utf8_lossy(&hdr[345..345 + pref_end]);
                        if pref.is_empty() {
                            name.into_owned()
                        } else {
                            format!("{pref}/{name}")
                        }
                    } else {
                        name.into_owned()
                    }
                };

                let mode = parse_tar_numeric(&hdr[100..108]).unwrap_or(0o644) as u32;
                let normalized = raw_path.replace('\\', "/");
                let mut stripped = normalized.as_str();
                while let Some(s) = stripped.strip_prefix("./") {
                    stripped = s;
                }
                stripped = stripped.trim_start_matches('/');
                if stripped.is_empty() || stripped.ends_with('/') {
                    continue;
                }
                let safe_rel = validate_safe_rel_path(stripped)?;
                if safe_rel.is_empty() {
                    continue;
                }
                out.push((safe_rel, tar_bytes[data_start..data_end].to_vec(), mode));
            }
            _ => {
                pending_long_name = None;
                pending_pax_path = None;
            }
        }
    }
    Ok(out)
}

fn classify_target_artifact_rel(rel: &str, mode: u32, skip_elf: bool) -> Option<bool> {
    let segs: Vec<&str> = rel.split('/').collect();
    if segs.len() < 2 {
        return None;
    }
    let dir_segs = &segs[..segs.len() - 1];
    let target_pos = dir_segs.iter().position(|&s| s == "target")?;
    let sub_dir = dir_segs[target_pos + 1..].join("/");
    if !PAD_TARGET_ARTIFACT_SUBDIRS.contains(&sub_dir.as_str()) {
        return Some(false);
    }
    let file_name = segs[segs.len() - 1];
    let low_fn = file_name.to_ascii_lowercase();
    let is_win_bin = low_fn.ends_with(".exe")
        || low_fn.ends_with(".dll")
        || low_fn.ends_with(".dll.a")
        || low_fn.ends_with(".lib");
    let is_unix_exec = !skip_elf && !file_name.contains('.') && (mode & 0o111) != 0;
    Some(is_win_bin || is_unix_exec)
}

pub(super) fn filter_pulled_pad_tar_entries(
    entries: Vec<(String, Vec<u8>, u32)>,
    is_single_file: bool,
    skip_elf: bool,
) -> Vec<(String, Vec<u8>, u32)> {
    let mut used = 0usize;
    let mut kept = Vec::with_capacity(entries.len());

    for (rel, data, mode) in entries {
        let low = rel.to_ascii_lowercase();
        if PAD_PULL_SKIP_EXTS.iter().any(|ext| low.ends_with(ext)) {
            continue;
        }
        let max_single = match classify_target_artifact_rel(&rel, mode, skip_elf) {
            Some(true) => PAD_PULL_MAX_BIN_BYTES,
            Some(false) => continue,
            None => {
                if is_single_file {
                    PAD_PULL_MAX_BIN_BYTES
                } else {
                    PAD_PULL_MAX_FILE_BYTES
                }
            }
        };
        if data.len() > max_single || used.saturating_add(data.len()) > PAD_PULL_BUDGET_BYTES {
            continue;
        }
        if skip_elf && data.starts_with(b"\x7fELF") {
            continue;
        }
        used += data.len();
        kept.push((rel, data, mode));
    }
    kept
}

fn build_remote_pad_pull_tar_b64_cmd(remote_src: &str) -> String {
    let q_src = shell_single_quote(remote_src);
    format!(
        r#"src={q_src}
if [ ! -e "$src" ]; then exit 0; fi
if [ -f "$src" ]; then
  sz=$(stat -c '%s' "$src" 2>/dev/null || echo 999999999)
  if [ "$sz" -le 25165824 ]; then
    printf 'F:'
    tar --format=gnu -cf - -C "$(dirname -- "$src")" -- "$(basename -- "$src")" | base64 | tr -d '\r\n'
  fi
  exit 0
fi
if [ ! -d "$src" ]; then exit 0; fi
cd "$src"
lst=$(mktemp /dev/shm/pad-pull.XXXXXX 2>/dev/null || mktemp)
trap 'rm -f "$lst"' EXIT
{{
  find . \( \
    -name .git -o -name .hg -o -name .svn -o -name .colab -o -name node_modules \
    -o -name .venv -o -name venv -o -name __pycache__ -o -name .pytest_cache \
    -o -name .mypy_cache -o -name .ruff_cache -o -name .zig-cache -o -name zig-cache \
    -o -name .next -o -name .nuxt -o -name .turbo -o -name CMakeFiles -o -name target \
  \) -prune -o -type f -size -16777217c \
    ! -iname '*.pdb' ! -iname '*.ilk' ! -iname '*.obj' ! -iname '*.o' \
    ! -iname '*.rlib' ! -iname '*.rmeta' ! -iname '*.d' ! -iname '*.pyc' ! -iname '*.a.tmp' \
    -print0
  find . \( \
    -name .git -o -name .hg -o -name .svn -o -name .colab -o -name node_modules \
    -o -name .venv -o -name venv -o -name __pycache__ \
  \) -prune -o -type d -name target -print0 | while IFS= read -r -d '' tdir; do
    for sub in release debug x86_64-pc-windows-gnu/release x86_64-pc-windows-gnu/debug aarch64-pc-windows-gnullvm/release aarch64-pc-windows-gnullvm/debug; do
      if [ -d "$tdir/$sub" ]; then
        find "$tdir/$sub" -maxdepth 1 -type f -size -25165825c \
          \( -iname '*.exe' -o -iname '*.dll' -o -iname '*.dll.a' -o -iname '*.lib' -o \( -executable ! -name '*.*' \) \) \
          -print0
      fi
    done
  done
}} | sort -zu > "$lst"
if [ -s "$lst" ]; then
  printf 'D:'
  tar --format=gnu --null -T "$lst" --no-recursion -cf - | base64 | tr -d '\r\n'
fi"#
    )
}

pub async fn pull_files_from_pad(
    transport: &PadTransport,
    workspace_root: &Path,
    remote_sub: Option<&str>,
    local_arg: Option<&str>,
) -> Result<(usize, u64, PathBuf)> {
    let sub = match remote_sub {
        Some(r) => validate_safe_rel_path(r)?,
        None => String::new(),
    };
    let remote_src = if sub.is_empty() {
        REMOTE_PAD_WORK.to_string()
    } else {
        format!("{REMOTE_PAD_WORK}/{sub}")
    };

    let dst_root = match local_arg {
        Some(p) => {
            let pb = PathBuf::from(p);
            if pb.is_absolute() {
                pb
            } else {
                workspace_root.join(pb)
            }
        }
        None => {
            let base = workspace_root.join(LOCAL_PAD_DEFAULT_DIR);
            if sub.is_empty() {
                base
            } else {
                base.join(&sub)
            }
        }
    };

    let cmd = build_remote_pad_pull_tar_b64_cmd(&remote_src);
    let res = transport.exec_bash_captured(&cmd, None, 120).await?;
    if res.code != 0 {
        bail!("Pull from remote scratchpad failed: {}", res.stderr.trim());
    }

    let trimmed = res.stdout.trim();
    if trimmed.is_empty() {
        return Ok((0, 0, dst_root));
    }
    let (is_single_file, b64_payload) = if let Some(rest) = trimmed.strip_prefix("F:") {
        (true, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix("D:") {
        (false, rest.trim())
    } else {
        bail!("Unexpected scratchpad pull stream header");
    };
    if b64_payload.is_empty() {
        return Ok((0, 0, dst_root));
    }

    let tar_bytes = B64_STD
        .decode(b64_payload)
        .context("Failed decoding base64 TAR stream from remote scratchpad")?;
    let parsed = parse_ustar_tar_in_ram(&tar_bytes)?;
    let skip_elf = cfg!(windows);
    let filtered = filter_pulled_pad_tar_entries(parsed, is_single_file, skip_elf);
    if filtered.is_empty() {
        return Ok((0, 0, dst_root));
    }

    fs::create_dir_all(&dst_root)?;
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for (safe_rel, bytes, _mode) in filtered {
        let out_path = dst_root.join(safe_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&out_path, &bytes)?;
        count += 1;
        total_bytes += bytes.len() as u64;
    }
    Ok((count, total_bytes, dst_root))
}

fn should_skip_pad_push_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".zig-cache"
            | "zig-cache"
            | "zig-out"
            | "__pycache__"
            | ".venv"
            | "venv"
    )
}

fn should_skip_pad_push_file(name: &str, data: &[u8]) -> bool {
    let lower = name.to_ascii_lowercase();
    if [
        ".exe", ".dll", ".pdb", ".obj", ".o", ".ilk", ".lib", ".exp", ".a", ".so", ".dylib",
        ".rlib", ".rmeta", ".pyc", ".d",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    data.len() >= 4 && &data[..4] == b"\x7fELF"
}

pub type PadPushEntry = (String, Vec<u8>);

pub fn collect_local_pad_push_entries(
    base_pad_dir: &Path,
    scan_dir: &Path,
) -> Result<(Vec<PadPushEntry>, usize)> {
    const MAX_SINGLE_FILE_BYTES: usize = 8 * 1024 * 1024;
    const MAX_TOTAL_PUSH_BYTES: usize = 24 * 1024 * 1024;

    let mut stack = vec![scan_dir.to_path_buf()];
    let mut out = Vec::new();
    let mut total_bytes: usize = 0;

    while let Some(dir) = stack.pop() {
        if !dir.exists() {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(&dir)?.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().to_string();
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if !should_skip_pad_push_dir(&fname) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let meta = entry.metadata()?;
            if meta.len() as usize > MAX_SINGLE_FILE_BYTES {
                continue;
            }
            let data = fs::read(&path)?;
            if should_skip_pad_push_file(&fname, &data) {
                continue;
            }
            if total_bytes.saturating_add(data.len()) > MAX_TOTAL_PUSH_BYTES {
                bail!("win_exec sync_to_pad exceeded 24 MiB safety cap; narrow workdir or sync_subpath.");
            }
            let rel = path
                .strip_prefix(base_pad_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let safe_rel = validate_safe_rel_path(&rel)?;
            if safe_rel.is_empty() {
                continue;
            }
            total_bytes += data.len();
            out.push((safe_rel, data));
        }
    }
    Ok((out, total_bytes))
}

pub async fn push_local_pad_dir_to_remote(
    tx: &PadTransport,
    base_pad_dir: &Path,
    scan_dir: &Path,
) -> Result<(usize, usize)> {
    let (entries, total_bytes) = collect_local_pad_push_entries(base_pad_dir, scan_dir)?;
    if entries.is_empty() {
        return Ok((0, 0));
    }
    let tar_refs: Vec<(&str, &[u8], bool)> = entries
        .iter()
        .map(|(rel, bytes)| (rel.as_str(), bytes.as_slice(), rel.ends_with(".sh")))
        .collect();
    let tar_payload = build_ustar_tar_in_ram(&tar_refs)?;
    let unpack_cmd =
        "mkdir -p /content/scratch/work && tar --no-same-owner --no-same-permissions -xf - -C /content/scratch/work";
    let res = tx
        .exec_bash_captured(unpack_cmd, Some(&tar_payload), 60)
        .await?;
    if res.code != 0 {
        bail!("Remote unpack exited {}: {}", res.code, res.stderr.trim());
    }
    Ok((entries.len(), total_bytes))
}
