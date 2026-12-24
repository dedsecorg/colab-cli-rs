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

pub fn generate_remote_pad_ctl_script() -> String {
    let zig_idx = concat!(
        "https",
        "://",
        "ziglang",
        ".",
        "org",
        "/download/index.json"
    );
    let zig_mirror = concat!(
        "https",
        "://",
        "pkg",
        ".",
        "hexops",
        ".",
        "org",
        "/zig/index.json"
    );
    let zig_cdn_fastly =
        concat!("https", "://", "ziglang", ".", "freetls", ".", "fastly", ".", "net");
    let zig_cdn_hexops = concat!("https", "://", "pkg", ".", "hexops", ".", "org", "/zig");
    let zig_cdn_linus = concat!("https", "://", "zig", ".", "linus", ".", "dev", "/zig");
    let rustup_url = concat!("https", "://", "sh", ".", "rustup", ".", "rs");
    let binstall_url = concat!(
        "https",
        "://",
        "github",
        ".",
        "com",
        "/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-x86_64-unknown-linux-musl.tgz"
    );
    let node_dist = concat!("https", "://", "nodejs", ".", "org", "/dist");
    let uv_install = concat!("https", "://", "astral", ".", "sh", "/uv/install.sh");

    let tpl = r#"#!/usr/bin/env bash
# __PAD_CTL_REV__
set -euo pipefail

PAD_ROOT="/content/scratch"
PAD_WORK="/content/scratch/work"
PAD_TC="/content/scratch/.toolchains"
PAD_BIN="$PAD_TC/bin"
mkdir -p "$PAD_WORK" "$PAD_BIN" "$PAD_TC/uv-cache" "$PAD_TC/uv-python"

cat > "$PAD_TC/env.sh" <<'ENVEOF'
export COLAB_PAD_ROOT="/content/scratch"
export COLAB_PAD_WORK="/content/scratch/work"
export COLAB_PAD_TC="/content/scratch/.toolchains"
export RUSTUP_HOME="/content/scratch/.toolchains/rustup"
export CARGO_HOME="/content/scratch/.toolchains/cargo"
export UV_CACHE_DIR="/content/scratch/.toolchains/uv-cache"
export UV_PYTHON_INSTALL_DIR="/content/scratch/.toolchains/uv-python"
export PATH="/content/scratch/.toolchains/bin:/content/scratch/.toolchains/cargo/bin:/content/scratch/.toolchains/node-current/bin:$HOME/.local/bin:$PATH"
if [ -f "/content/scratch/.toolchains/c-env.sh" ]; then
  . "/content/scratch/.toolchains/c-env.sh"
fi
ENVEOF

. "$PAD_TC/env.sh"

install_zig() {
  local req="${1:-latest}"
  local meta
  meta="$(python3 - "$req" "__ZIG_IDX__" "__ZIG_MIRROR__" "__ZIG_CDN_FASTLY__" "__ZIG_CDN_HEXOPS__" "__ZIG_CDN_LINUS__" <<'PYEOF'
import json, sys, urllib.request

req, primary, mirror = sys.argv[1], sys.argv[2], sys.argv[3]
cdn_bases = sys.argv[4:]

def load_json(u):
    r = urllib.request.Request(u, headers={"User-Agent": "colab-cli-pad"})
    with urllib.request.urlopen(r, timeout=10) as resp:
        return json.loads(resp.read().decode("utf-8"))

def ver_key(s):
    return [(1, int(x)) if x.isdigit() else (0, x) for x in s.replace("-", ".").replace("+", ".").split(".")]

def is_stable_semver(s):
    parts = s.split(".")
    return "-" not in s and "+" not in s and len(parts) >= 2 and all(p.isdigit() for p in parts) and int(parts[0]) < 100

used_mirror = False
try:
    data = load_json(primary)
except Exception:
    data = load_json(mirror)
    used_mirror = True

key = None
if req in ("latest", "stable"):
    versions = [k for k in data.keys() if is_stable_semver(k)]
    versions.sort(key=ver_key, reverse=True)
    key = versions[0] if versions else ("master" if "master" in data else None)
elif req in data:
    key = req
else:
    matches = [k for k in data.keys() if k.startswith(req)]
    if matches:
        matches.sort(key=ver_key)
        key = matches[-1]
    elif not used_mirror:
        mdata = load_json(mirror)
        if req in mdata:
            data = mdata
            key = req
        else:
            mmatches = [k for k in mdata.keys() if k.startswith(req)]
            if mmatches:
                data = mdata
                mmatches.sort(key=ver_key)
                key = mmatches[-1]

if not key or key not in data:
    sys.exit(f"Zig version '{req}' not found")
entry = data[key].get("x86_64-linux") or data[key].get("linux-x86_64")
if not entry or "tarball" not in entry:
    sys.exit(f"No x86_64-linux prebuilt tarball for Zig '{key}'")
tarball = entry["tarball"]
shasum = entry.get("shasum", "").strip()
fname = tarball.rsplit("/", 1)[-1]
urls = []
if fname.endswith(".tar.xz"):
    for base in cdn_bases:
        u = f"{base.rstrip('/')}/{fname}"
        if u not in urls:
            urls.append(u)
if tarball not in urls:
    urls.append(tarball)
print(f"{key}|{shasum}|{' '.join(urls)}")
PYEOF
)"
  local ver rest shasum urls
  ver="${meta%%|*}"
  rest="${meta#*|}"
  shasum="${rest%%|*}"
  urls="${rest#*|}"
  local dest="$PAD_TC/zig-$ver"
  if [ ! -x "$dest/zig" ]; then
    local tmp archive fetched=0 candidate
    tmp="$(mktemp -d "$PAD_TC/.tmp-zig.XXXXXX")"
    archive="$tmp/zig.tar.xz"
    for candidate in $urls; do
      rm -f "$archive"
      if curl -fsSL --connect-timeout 8 --speed-time 12 --speed-limit 65536 --max-time 90 -o "$archive" "$candidate" 2>/dev/null; then
        if [ -n "$shasum" ] && ! printf '%s  %s\n' "$shasum" "$archive" | sha256sum -c - >/dev/null 2>&1; then
          rm -f "$archive"
          continue
        fi
        rm -rf "$tmp/unpack"
        mkdir -p "$tmp/unpack"
        if tar -xJf "$archive" -C "$tmp/unpack" --strip-components=1 2>/dev/null && [ -x "$tmp/unpack/zig" ]; then
          rm -f "$archive"
          rm -rf "$dest"
          mv "$tmp/unpack" "$dest"
          rm -rf "$tmp"
          fetched=1
          break
        fi
      fi
    done
    if [ "$fetched" -ne 1 ]; then
      rm -rf "$tmp"
      echo "Failed downloading Zig $ver from all mirrors" >&2
      return 1
    fi
  fi
  ln -sfn "$dest" "$PAD_TC/zig-current"
  ln -sfn "$PAD_TC/zig-current/zig" "$PAD_BIN/zig"
  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig cc "$@"\n' > "$PAD_BIN/zig-cc"
  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig c++ "$@"\n' > "$PAD_BIN/zig-c++"
  chmod +x "$PAD_BIN/zig-cc" "$PAD_BIN/zig-c++"
  ensure_win_shims
}

ensure_win_shims() {
  if [ ! -x "$PAD_BIN/zig" ]; then
    return 0
  fi
  if [ ! -f "$PAD_TC/winlib/.v7" ] || [ ! -s "$PAD_TC/winlib/libsynchronization.a" ]; then
    rm -rf "$PAD_TC/winlib"
    mkdir -p "$PAD_TC/winlib"
    cat > "$PAD_TC/winlib/synchronization.def" <<'DEFEOF'
LIBRARY api-ms-win-core-synch-l1-2-0.dll
EXPORTS
WaitOnAddress
WakeByAddressAll
WakeByAddressSingle
DEFEOF
    "$PAD_BIN/zig" dlltool -m i386:x86-64 -d "$PAD_TC/winlib/synchronization.def" -l "$PAD_TC/winlib/libsynchronization.a" >/dev/null 2>&1 || true
    cp -f "$PAD_TC/winlib/libsynchronization.a" "$PAD_TC/winlib/libsynchronization.dll.a" 2>/dev/null || true
    touch "$PAD_TC/winlib/.v7"
  fi

  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig ar "$@"\n' > "$PAD_BIN/zig-ar"
  printf '#!/usr/bin/env bash\nexec /content/scratch/.toolchains/bin/zig ranlib "$@"\n' > "$PAD_BIN/zig-ranlib"
  chmod +x "$PAD_BIN/zig-ar" "$PAD_BIN/zig-ranlib"

  cat > "$PAD_BIN/x86_64-w64-mingw32-dlltool" <<'DLLEOF'
#!/usr/bin/env bash
args=()
while [ $# -gt 0 ]; do
  case "$1" in
    -f|--temp-prefix) shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
exec /content/scratch/.toolchains/bin/zig dlltool "${args[@]}"
DLLEOF
  chmod +x "$PAD_BIN/x86_64-w64-mingw32-dlltool"

  cat > "$PAD_BIN/zig-cc-win" <<'ZCWEOF'
#!/usr/bin/env python3
import os, shlex, sys

def expand_args(argv):
    out = []
    for a in argv:
        if a.startswith("@") and os.path.isfile(a[1:]):
            raw = open(a[1:], "r", encoding="utf-8", errors="replace").read()
            out.extend(shlex.split(raw))
        else:
            out.append(a)
    return out

prog = os.path.basename(sys.argv[0]).lower()
is_cxx = ("cxx" in prog) or ("g++" in prog) or ("c++" in prog) or (os.environ.get("ZIG_WIN_MODE") == "c++")
raw_args = expand_args(sys.argv[1:])

is_no_link = any(
    a in ("-c", "-S", "-E", "-M", "-MM", "-v", "--version", "-V", "-dumpmachine", "-dumpversion")
    for a in raw_args
)
has_crt2 = any(a.endswith(("crt2.o", "dllcrt2.o")) for a in raw_args)

user_lib_dirs = ["/content/scratch/.toolchains/winlib"]
idx = 0
while idx < len(raw_args):
    cur = raw_args[idx]
    d = None
    if cur == "-L" and idx + 1 < len(raw_args):
        d = raw_args[idx + 1]
        idx += 2
    elif cur.startswith("-L") and len(cur) > 2:
        d = cur[2:]
        idx += 1
    else:
        idx += 1
    if d and os.path.isdir(d) and ("/rustlib/" not in d) and (not d.startswith("/usr")):
        if d not in user_lib_dirs:
            user_lib_dirs.append(d)

def archive_needs_cxx(path):
    try:
        blob = open(path, "rb").read(4 * 1024 * 1024)
        return any(sym in blob for sym in (b"_Znw", b"_Zdl", b"_ZNSt", b"__cxa_", b"__gxx_personality"))
    except Exception:
        return False

def resolve_user_archive(spec, prefer_static):
    if spec in ("synchronization", ":libsynchronization.a"):
        p = "/content/scratch/.toolchains/winlib/libsynchronization.a"
        return p if os.path.isfile(p) else None
    if spec.startswith(":"):
        fname = spec[1:]
        for d in user_lib_dirs:
            p = os.path.join(d, fname)
            if os.path.isfile(p):
                return p
        return None
    if not prefer_static:
        for d in user_lib_dirs:
            for cand in (f"lib{spec}.dll.a", f"{spec}.dll.a"):
                p = os.path.join(d, cand)
                if os.path.isfile(p):
                    return p
            for cand in (f"{spec}.dll", f"lib{spec}.dll"):
                if os.path.isfile(os.path.join(d, cand)):
                    return None
    for d in user_lib_dirs:
        for cand in (f"lib{spec}.a", f"{spec}.a", f"{spec}.lib"):
            p = os.path.join(d, cand)
            if os.path.isfile(p):
                return p
    return None

drop_exact = {
    "-fno-use-linker-plugin",
    "-nodefaultlibs",
    "-Wl,--disable-auto-image-base",
    "-Wl,--enable-auto-image-base",
    "-Wl,--enable-runtime-pseudo-reloc",
    "-Wl,--large-address-aware",
    "-Wl,-O1",
}
drop_libs = {"gcc", "msvcrt", "mingwex", "mingw32", ":libpthread.a"}
cxx_libs = {"stdc++", "c++", "c++abi"}

zig_win_target = (
    "aarch64-windows-gnu"
    if prog.startswith("aarch64-w64-mingw32-")
    else os.environ.get("COLAB_PAD_ZIG_WIN_TARGET", "x86_64-windows-gnu")
)
cmd = [
    "/content/scratch/.toolchains/bin/zig",
    "cc",
    "-target",
    zig_win_target,
]
if not is_no_link:
    cmd.append("-L/content/scratch/.toolchains/winlib")
    if has_crt2:
        cmd.append("-nostartfiles")

bstatic = False
skip_next = False
for i, a in enumerate(raw_args):
    if skip_next:
        skip_next = False
        continue
    if a in drop_exact or a.startswith("--target="):
        continue
    if a == "-target" and i + 1 < len(raw_args):
        skip_next = True
        continue
    if a in ("-static", "-Wl,-Bstatic", "-Wl,-dn", "-Wl,-non_shared"):
        bstatic = True
    elif a in ("-Wl,-Bdynamic", "-Wl,-dy", "-Wl,-call_shared"):
        bstatic = False

    lib_spec = None
    if a == "-l" and i + 1 < len(raw_args):
        lib_spec = raw_args[i + 1]
        skip_next = True
    elif a.startswith("-l") and len(a) > 2:
        lib_spec = a[2:]

    if lib_spec is not None:
        if lib_spec in cxx_libs:
            is_cxx = True
            continue
        if is_no_link or lib_spec in drop_libs:
            continue
        if lib_spec == "gcc_eh":
            cmd.append("-lunwind")
            continue
        resolved = resolve_user_archive(lib_spec, bstatic)
        if resolved:
            if not is_cxx and archive_needs_cxx(resolved):
                is_cxx = True
            cmd.append(resolved)
        else:
            cmd.append(f"-l{lib_spec}")
        continue

    if is_no_link:
        if a == "-L" and i + 1 < len(raw_args):
            skip_next = True
            continue
        if a.startswith(("-Wl,", "-L")):
            continue
    else:
        if not is_cxx and a.endswith((".a", ".o", ".obj")) and os.path.isfile(a):
            if archive_needs_cxx(a):
                is_cxx = True

    if a.startswith("-Wl,") and a.endswith(".def") and "," not in a[4:]:
        if not is_no_link:
            cmd.append(a[4:])
        continue
    cmd.append(a)

if is_cxx:
    cmd[1] = "c++"

os.execv(cmd[0], cmd)
ZCWEOF
  chmod +x "$PAD_BIN/zig-cc-win"

  printf '#!/usr/bin/env bash\nZIG_WIN_MODE=c++ exec /content/scratch/.toolchains/bin/zig-cc-win "$@"\n' > "$PAD_BIN/zig-cxx-win"
  ln -sf "$PAD_BIN/zig-cc-win" "$PAD_BIN/x86_64-w64-mingw32-gcc"
  ln -sf "$PAD_BIN/zig-cxx-win" "$PAD_BIN/x86_64-w64-mingw32-g++"
  ln -sf "$PAD_BIN/zig-ar" "$PAD_BIN/x86_64-w64-mingw32-ar"
  ln -sf "$PAD_BIN/zig-ranlib" "$PAD_BIN/x86_64-w64-mingw32-ranlib"
  ln -sf "$PAD_BIN/zig-cc-win" "$PAD_BIN/aarch64-w64-mingw32-gcc"
  ln -sf "$PAD_BIN/zig-cxx-win" "$PAD_BIN/aarch64-w64-mingw32-g++"
  ln -sf "$PAD_BIN/zig-ar" "$PAD_BIN/aarch64-w64-mingw32-ar"
  ln -sf "$PAD_BIN/zig-ranlib" "$PAD_BIN/aarch64-w64-mingw32-ranlib"
  chmod +x "$PAD_BIN/zig-cxx-win"
}

install_rust() {
  local req="${1:-stable}"
  local tc="$req"
  local add_win=0
  if [ "$req" = "win" ] || [ "$req" = "windows" ]; then
    tc="stable"
    add_win=1
  fi
  if [ ! -x "$CARGO_HOME/bin/rustup" ]; then
    curl -fsSL "__RUSTUP_URL__" | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "$tc"
  else
    "$CARGO_HOME/bin/rustup" toolchain install "$tc" --profile minimal
    "$CARGO_HOME/bin/rustup" default "$tc"
  fi
  if [ "$add_win" -eq 1 ]; then
    "$CARGO_HOME/bin/rustup" target add x86_64-pc-windows-gnu
    "$CARGO_HOME/bin/rustup" target add aarch64-pc-windows-gnullvm >/dev/null 2>&1 || true
  fi
  if [ ! -x "$CARGO_HOME/bin/cargo-binstall" ]; then
    local tmp
    tmp="$(mktemp -d "$PAD_TC/.tmp-binstall.XXXXXX")"
    if curl -fsSL "__BINSTALL_URL__" | tar -xz -C "$tmp" 2>/dev/null; then
      mv "$tmp/cargo-binstall" "$CARGO_HOME/bin/cargo-binstall"
      chmod +x "$CARGO_HOME/bin/cargo-binstall"
    fi
    rm -rf "$tmp"
  fi
}

install_node() {
  local req="${1:-lts}"
  local vtag
  vtag="$(python3 - "$req" "__NODE_DIST__/index.json" <<'PYEOF'
import json, sys, urllib.request

req, idx_url = sys.argv[1].lower(), sys.argv[2]
r = urllib.request.Request(idx_url, headers={"User-Agent": "colab-cli-pad"})
with urllib.request.urlopen(r, timeout=15) as resp:
    items = json.loads(resp.read().decode("utf-8"))

chosen = None
if req == "lts":
    chosen = next((x["version"] for x in items if x.get("lts")), items[0]["version"])
elif req in ("latest", "current"):
    chosen = items[0]["version"]
else:
    norm = req if req.startswith("v") else f"v{req}"
    chosen = next((x["version"] for x in items if x["version"] == norm or x["version"].startswith(norm + ".")), None)

if not chosen:
    sys.exit(f"Node version '{req}' not found")
print(chosen)
PYEOF
)"
  local dest="$PAD_TC/node-$vtag"
  if [ ! -x "$dest/bin/node" ]; then
    local tmp
    tmp="$(mktemp -d "$PAD_TC/.tmp-node.XXXXXX")"
    curl -fsSL "__NODE_DIST__/$vtag/node-$vtag-linux-x64.tar.xz" | tar -xJ -C "$tmp" --strip-components=1
    rm -rf "$dest"
    mv "$tmp" "$dest"
  fi
  ln -sfn "$dest" "$PAD_TC/node-current"
  for b in node npm npx corepack; do
    if [ -e "$PAD_TC/node-current/bin/$b" ]; then
      ln -sfn "$PAD_TC/node-current/bin/$b" "$PAD_BIN/$b"
    fi
  done
}

install_c() {
  local flavor="${1:-zig}"
  case "$flavor" in
    zig|zig-cc|clang)
      if [ ! -x "$PAD_BIN/zig" ]; then install_zig latest; fi
      printf 'export CC="/content/scratch/.toolchains/bin/zig-cc"\nexport CXX="/content/scratch/.toolchains/bin/zig-c++"\n' > "$PAD_TC/c-env.sh"
      ;;
    gcc|gnu|native)
      printf 'export CC="gcc"\nexport CXX="g++"\n' > "$PAD_TC/c-env.sh"
      ;;
    *)
      echo "Unsupported C flavor '$flavor' (use c@zig or c@gcc)" >&2
      return 1
      ;;
  esac
}

install_python() {
  local req="${1:-3.13}"
  if ! command -v uv >/dev/null 2>&1; then
    curl -LsSf "__UV_INSTALL__" | env UV_INSTALL_DIR="$PAD_BIN" INSTALLER_NO_MODIFY_PATH=1 sh
  fi
  if [ "$req" != "system" ] && [ "$req" != "native" ]; then
    uv python install "$req"
    uv venv --python "$req" --allow-existing "$PAD_WORK/.venv"
  fi
}

start_bridge() {
  local bport="${1:-9932}"
  local btok="${2:-}"
  if [ -z "$btok" ]; then
    if [ -s "$PAD_TC/.bridge.token" ]; then
      btok="$(cat "$PAD_TC/.bridge.token")"
    else
      btok="$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')"
    fi
  fi
  umask 077
  printf '%s' "$btok" > "$PAD_TC/.bridge.token"
  chmod 600 "$PAD_TC/.bridge.token" 2>/dev/null || true
  umask 022
  cat > "$PAD_TC/pad-bridge.py" <<'PYBRIDGE'
import base64, hmac, http.server, json, os, signal, socketserver, subprocess, sys, time

PORT = int(sys.argv[1])
TOKEN = sys.argv[2]
MAX_BODY_BYTES = 64 * 1024 * 1024
TC_DIR = "/content/scratch/.toolchains"
WORK_DIR = "/content/scratch/work"
PID_FILE = TC_DIR + "/.bridge.pid"
os.makedirs(TC_DIR, exist_ok=True)
os.makedirs(WORK_DIR, exist_ok=True)
try:
    os.setsid()
except OSError:
    pass

if os.path.exists(PID_FILE):
    try:
        old_pid = int(open(PID_FILE).read().strip())
        if old_pid != os.getpid():
            os.kill(old_pid, signal.SIGTERM)
            for _ in range(15):
                time.sleep(0.05)
                os.kill(old_pid, 0)
            os.kill(old_pid, signal.SIGKILL)
    except Exception:
        pass

with open(PID_FILE, "w") as f:
    f.write(str(os.getpid()))

class ReusableTCPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    allow_reuse_address = True
    daemon_threads = True

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 60

    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status, obj):
        raw = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        if status >= 400:
            self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)

    def _check_auth(self):
        provided = self.headers.get("X-Colab-Pad-Token", "")
        if self.headers.get("Origin") or not hmac.compare_digest(provided, TOKEN):
            self._send_json(403, {"error": "forbidden"})
            return False
        return True

    def do_GET(self):
        if not self._check_auth():
            return
        if self.path == "/health":
            self._send_json(200, {"status": "ok", "v": 2, "ready": os.path.exists(TC_DIR + "/.ready")})
        else:
            self._send_json(404, {"error": "not_found"})

    def do_POST(self):
        if not self._check_auth():
            return
        if self.path != "/exec":
            self._send_json(404, {"error": "not_found"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        if length < 0 or length > MAX_BODY_BYTES:
            self._send_json(413, {"error": "payload_too_large"})
            return
        body = json.loads(self.rfile.read(length).decode("utf-8"))
        cmd = body.get("cmd", "")
        in_b64 = body.get("stdin_b64", "")
        timeout = float(body.get("timeout", 180))
        inp = base64.b64decode(in_b64) if in_b64 else None
        try:
            p = subprocess.Popen(
                ["/bin/bash", "-c", cmd],
                stdin=subprocess.PIPE if inp is not None else subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
            )
            try:
                out_b, err_b = p.communicate(input=inp, timeout=timeout)
                self._send_json(200, {
                    "code": p.returncode,
                    "stdout_b64": base64.b64encode(out_b).decode("ascii"),
                    "stderr_b64": base64.b64encode(err_b).decode("ascii"),
                })
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                out_b, err_b = p.communicate()
                err_b = (err_b or b"") + f"\nCommand timed out after {timeout}s".encode("utf-8")
                self._send_json(200, {
                    "code": 124,
                    "stdout_b64": base64.b64encode(out_b or b"").decode("ascii"),
                    "stderr_b64": base64.b64encode(err_b).decode("ascii"),
                })
        except Exception as e:
            self._send_json(500, {"error": str(e)})

ReusableTCPServer(("127.0.0.1", PORT), Handler).serve_forever()
PYBRIDGE

  if curl -fsS --max-time 1 -H "X-Colab-Pad-Token: $btok" "http://127.0.0.1:$bport/health" 2>/dev/null | grep -q '"status"'; then
    return 0
  fi
  fuser -k "${bport}/tcp" >/dev/null 2>&1 || true
  setsid nohup python3 -u "$PAD_TC/pad-bridge.py" "$bport" "$btok" </dev/null >"$PAD_TC/bridge.log" 2>&1 &
}

cmd="${1:-warm}"
shift || true

case "$cmd" in
  win-shims)
    ensure_win_shims
    ;;
  bridge)
    start_bridge "${1:-9932}" "${2:-}"
    ;;
  warm)
    ensure_win_shims
    start_bridge 9932 ""
    if [ -f "$PAD_TC/.ready" ]; then exit 0; fi
    install_zig latest &
    p_zig=$!
    install_rust stable &
    p_rust=$!
    install_node lts &
    p_node=$!
    wait "$p_zig" "$p_rust" "$p_node"
    if [ ! -f "$PAD_TC/c-env.sh" ]; then
      printf 'export CC="gcc"\nexport CXX="g++"\n' > "$PAD_TC/c-env.sh"
    fi
    date -u +"%Y-%m-%dT%H:%M:%SZ" > "$PAD_TC/.ready"
    ;;
  use)
    for spec in "$@"; do
      kind="${spec%%@*}"
      ver="${spec#*@}"
      if [ "$ver" = "$spec" ]; then ver=""; fi
      case "$kind" in
        zig) install_zig "${ver:-latest}" ;;
        rust) install_rust "${ver:-stable}" ;;
        c) install_c "${ver:-zig}" ;;
        node) install_node "${ver:-lts}" ;;
        python) install_python "${ver:-3.13}" ;;
        *) echo "Unknown toolchain '$spec'" >&2; exit 1 ;;
      esac
    done
    ;;
  status)
    echo "[pad] Workspace: $PAD_WORK (ready=$( [ -f "$PAD_TC/.ready" ] && echo yes || echo warming ))"
    echo "  zig:    $(zig version 2>/dev/null || echo 'not loaded')"
    echo "  rust:   $(rustc --version 2>/dev/null || echo 'not loaded') | binstall: $(cargo-binstall -V 2>/dev/null || echo 'no')"
    echo "  c/cuda: $(gcc --version 2>/dev/null | head -n1 || echo 'none') (CC=${CC:-gcc}) | nvcc: $(nvcc --version 2>/dev/null | awk '/release/ {print $5}' | tr -d ',' || echo 'n/a')"
    echo "  node:   $(node -v 2>/dev/null || echo 'not loaded') | npm: $(npm -v 2>/dev/null || echo 'n/a')"
    echo "  python: $(python3 --version 2>/dev/null || echo 'none') | uv: $(uv --version 2>/dev/null || echo 'none')"
    echo "  system: $(nproc) vCPU(s) | disk free: $(df -h /content | awk 'NR==2 {print $4 " / " $2}')"
    ;;
esac
"#;

    tpl.replace("__PAD_CTL_REV__", CURRENT_PAD_CTL_REV)
        .replace("__ZIG_IDX__", zig_idx)
        .replace("__ZIG_MIRROR__", zig_mirror)
        .replace("__ZIG_CDN_FASTLY__", zig_cdn_fastly)
        .replace("__ZIG_CDN_HEXOPS__", zig_cdn_hexops)
        .replace("__ZIG_CDN_LINUS__", zig_cdn_linus)
        .replace("__RUSTUP_URL__", rustup_url)
        .replace("__BINSTALL_URL__", binstall_url)
        .replace("__NODE_DIST__", node_dist)
        .replace("__UV_INSTALL__", uv_install)
}

pub fn build_autowarm_shell_cmd() -> String {
    format!(
        "mkdir -p {tc} {work} && if [ ! -f {ready} ]; then setsid nohup flock -n {lock} nice -n 15 /bin/bash {script} warm </dev/null >{log} 2>&1 & fi",
        tc = REMOTE_PAD_TC,
        work = REMOTE_PAD_WORK,
        ready = REMOTE_PAD_READY,
        lock = REMOTE_PAD_LOCK,
        script = REMOTE_PAD_SCRIPT,
        log = REMOTE_PAD_LOG,
    )
}

const CTL_SCRIPT_VERIFY_TTL: Duration = Duration::from_secs(300);

fn ctl_script_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn ctl_script_cache_key(transport: &PadTransport) -> String {
    match transport {
        PadTransport::Bridge {
            session_name,
            endpoint,
            token,
            ..
        } => format!("bridge:{session_name}:{endpoint}:{token}"),
        PadTransport::Ssh {
            session_name,
            proxy_cmd,
            ..
        } => format!("ssh:{session_name}:{proxy_cmd}"),
        PadTransport::Kernel {
            session_name,
            params,
        } => {
            let (live_url, _) = resolve_live_creds_for_url(&params.url, &params.token);
            format!("kernel:{session_name}:{live_url}")
        }
    }
}

pub fn invalidate_ctl_script_cache(session_name: &str) {
    if let Ok(mut map) = ctl_script_cache().lock() {
        let needle = format!(":{session_name}:");
        map.retain(|k, _| !k.contains(&needle));
    }
}

pub async fn ensure_ctl_script(transport: &PadTransport) -> Result<()> {
    // Kernel transport enforces and materializes pad-ctl.sh inside the persistent Python kernel RAM/VFS invariant.
    if matches!(transport, PadTransport::Kernel { .. }) {
        return Ok(());
    }
    let key = ctl_script_cache_key(transport);
    if let Ok(map) = ctl_script_cache().lock() {
        if let Some(verified_at) = map.get(&key) {
            if verified_at.elapsed() < CTL_SCRIPT_VERIFY_TTL {
                return Ok(());
            }
        }
    }
    let check = format!(
        "if grep -q '# {CURRENT_PAD_CTL_REV}' {REMOTE_PAD_SCRIPT} 2>/dev/null; then exit 0; fi; \
         mkdir -p {REMOTE_PAD_TC} {REMOTE_PAD_WORK} && \
         _tmp=\"{REMOTE_PAD_SCRIPT}.tmp.$$\" && cat > \"$_tmp\" && chmod 700 \"$_tmp\" && mv -f \"$_tmp\" {REMOTE_PAD_SCRIPT}"
    );
    let script = generate_remote_pad_ctl_script();
    let res = transport
        .exec_bash_captured(&check, Some(script.as_bytes()), 25)
        .await?;
    if res.code != 0 {
        bail!("Failed staging remote pad-ctl.sh: {}", res.stderr.trim());
    }
    if let Ok(mut map) = ctl_script_cache().lock() {
        map.insert(key, std::time::Instant::now());
    }
    Ok(())
}

pub async fn bootstrap_remote_bridge_via_kernel(
    session_name: &str,
    params: &PadKernelParams,
    autowarm: bool,
) -> Result<String> {
    let ktx = PadTransport::Kernel {
        session_name: session_name.to_string(),
        params: params.clone(),
    };
    ensure_ctl_script(&ktx).await?;
    let bridge_tok = generate_pad_bridge_token();
    let cmd = if autowarm {
        format!(
            "/bin/bash {REMOTE_PAD_SCRIPT} bridge {REMOTE_PAD_BRIDGE_PORT} {bridge_tok} && {}",
            build_autowarm_shell_cmd()
        )
    } else {
        format!("/bin/bash {REMOTE_PAD_SCRIPT} bridge {REMOTE_PAD_BRIDGE_PORT} {bridge_tok}")
    };
    let res = ktx.exec_bash_captured(&cmd, None, 20).await?;
    if res.code != 0 {
        bail!(
            "Remote pad bridge bootstrap exited {}: {}",
            res.code,
            res.stderr.trim()
        );
    }
    Ok(bridge_tok)
}

pub async fn trigger_autowarm(transport: &PadTransport) -> Result<()> {
    ensure_ctl_script(transport).await?;
    let cmd = build_autowarm_shell_cmd();
    let _ = transport.exec_bash_captured(&cmd, None, 15).await?;
    Ok(())
}

pub fn resolve_pad_windows_arch_from(env_override: Option<&str>, host_arch: &str) -> &'static str {
    if let Some(raw) = env_override {
        match raw.trim().to_ascii_lowercase().as_str() {
            "arm64" | "aarch64" => return "aarch64",
            "x64" | "x86_64" | "amd64" => return "x86_64",
            _ => {}
        }
    }
    if host_arch.eq_ignore_ascii_case("aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

pub fn resolve_pad_windows_arch() -> &'static str {
    let env_val = std::env::var("COLAB_PAD_WIN_ARCH").ok();
    resolve_pad_windows_arch_from(env_val.as_deref(), std::env::consts::ARCH)
}

pub fn build_pad_run_shell_cmd(
    user_cmd: &str,
    rel_workdir: Option<&str>,
    windows_target: bool,
) -> Result<String> {
    build_pad_run_shell_cmd_for_arch(
        user_cmd,
        rel_workdir,
        windows_target,
        resolve_pad_windows_arch(),
    )
}

pub fn build_pad_run_shell_cmd_for_arch(
    user_cmd: &str,
    rel_workdir: Option<&str>,
    windows_target: bool,
    win_arch: &str,
) -> Result<String> {
    let sub = match rel_workdir {
        Some(r) => validate_safe_rel_path(r)?,
        None => String::new(),
    };
    let target_dir = if sub.is_empty() {
        REMOTE_PAD_WORK.to_string()
    } else {
        format!("{REMOTE_PAD_WORK}/{sub}")
    };
    let q_dir = shell_single_quote(&target_dir);

    let win_exports = if !windows_target {
        ""
    } else if win_arch.eq_ignore_ascii_case("aarch64") {
        "/bin/bash /content/scratch/.toolchains/pad-ctl.sh win-shims >/dev/null 2>&1 || true; \
         if [ -x /content/scratch/.toolchains/cargo/bin/rustup ]; then \
           /content/scratch/.toolchains/cargo/bin/rustup target add aarch64-pc-windows-gnullvm >/dev/null 2>&1 || true; \
         fi; \
         export CARGO_BUILD_TARGET='aarch64-pc-windows-gnullvm' \
         CARGO_TARGET_AARCH64_PC_WINDOWS_GNULLVM_LINKER='/content/scratch/.toolchains/bin/zig-cc-win' \
         CC_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-cc-win' \
         CXX_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-cxx-win' \
         AR_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-ar' \
         RANLIB_aarch64_pc_windows_gnullvm='/content/scratch/.toolchains/bin/zig-ranlib' \
         WIN_CC='/content/scratch/.toolchains/bin/zig-cc-win' \
         WIN_CXX='/content/scratch/.toolchains/bin/zig-cxx-win' \
         WIN_AR='/content/scratch/.toolchains/bin/zig-ar' \
         WIN_RANLIB='/content/scratch/.toolchains/bin/zig-ranlib' \
         COLAB_PAD_ZIG_WIN_TARGET='aarch64-windows-gnu' \
         COLAB_PAD_ZIG_TARGET='aarch64-windows'; "
    } else {
        "/bin/bash /content/scratch/.toolchains/pad-ctl.sh win-shims >/dev/null 2>&1 || true; \
         if [ -x /content/scratch/.toolchains/cargo/bin/rustup ]; then \
           /content/scratch/.toolchains/cargo/bin/rustup target add x86_64-pc-windows-gnu >/dev/null 2>&1 || true; \
         fi; \
         export CARGO_BUILD_TARGET='x86_64-pc-windows-gnu' \
         CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER='/content/scratch/.toolchains/bin/zig-cc-win' \
         CC_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-cc-win' \
         CXX_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-cxx-win' \
         AR_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-ar' \
         RANLIB_x86_64_pc_windows_gnu='/content/scratch/.toolchains/bin/zig-ranlib' \
         WIN_CC='/content/scratch/.toolchains/bin/zig-cc-win' \
         WIN_CXX='/content/scratch/.toolchains/bin/zig-cxx-win' \
         WIN_AR='/content/scratch/.toolchains/bin/zig-ar' \
         WIN_RANLIB='/content/scratch/.toolchains/bin/zig-ranlib' \
         COLAB_PAD_ZIG_WIN_TARGET='x86_64-windows-gnu' \
         COLAB_PAD_ZIG_TARGET='x86_64-windows'; "
    };

    Ok(format!(
        "mkdir -p {q_dir} && \
         if [ ! -f {ready} ] && [ -f {script} ] && ! flock -n -s {lock} true 2>/dev/null; then \
           echo '[pad] Waiting briefly for background toolchain unpack...' >&2; \
           flock -s {lock} true; \
         fi && \
         . {tc}/env.sh 2>/dev/null || true && \
         JOBS=$(( $(nproc) > 1 ? $(nproc) - 1 : 1 )) && \
         export CARGO_BUILD_JOBS=\"$JOBS\" CMAKE_BUILD_PARALLEL_LEVEL=\"$JOBS\" MAKEFLAGS=\"-j$JOBS\" && \
         {win_exports}cd {q_dir} && nice -n 10 /bin/bash -c {q_cmd}",
        ready = REMOTE_PAD_READY,
        script = REMOTE_PAD_SCRIPT,
        lock = REMOTE_PAD_LOCK,
        tc = REMOTE_PAD_TC,
        q_cmd = shell_single_quote(user_cmd),
    ))
}

pub fn build_pad_init_shell_cmd(template: PadTemplate, name_opt: Option<&str>) -> Result<String> {
    let sub = match name_opt {
        Some(n) => validate_safe_rel_path(n)?,
        None => String::new(),
    };
    let body = match template {
        PadTemplate::Rust => "if [ ! -f Cargo.toml ]; then cargo init --bin .; fi",
        PadTemplate::Zig => "if [ ! -f build.zig ]; then zig init; fi",
        PadTemplate::C => {
            "mkdir -p src && \
             if [ ! -f src/main.c ]; then printf '#include <stdio.h>\\n\\nint main(void) {\\n    printf(\"hello from colab scratchpad\\\\n\");\\n    return 0;\\n}\\n' > src/main.c; fi && \
             if [ ! -f Makefile ]; then printf 'CC ?= gcc\\nCFLAGS ?= -O2 -Wall -Wextra\\n\\nall: app\\napp: src/main.c\\n\\t$(CC) $(CFLAGS) -o app src/main.c\\nwin: src/main.c\\n\\tzig cc -target x86_64-windows-gnu -O2 -o app.exe src/main.c\\n' > Makefile; fi"
        }
        PadTemplate::Cuda => {
            "mkdir -p src && \
             if [ ! -f src/kernel.cu ]; then printf '#include <stdio.h>\\n#include <cuda_runtime.h>\\n\\n__global__ void hello_gpu(void) {\\n    if (threadIdx.x == 0) printf(\"GPU kernel thread 0 ready\\\\n\");\\n}\\n\\nint main(void) {\\n    hello_gpu<<<1, 32>>>();\\n    cudaDeviceSynchronize();\\n    return 0;\\n}\\n' > src/kernel.cu; fi && \
             if [ ! -f Makefile ]; then printf 'NVCC ?= nvcc\\nNVCCFLAGS ?= -O3 -arch=native\\n\\nall: kernel\\nkernel: src/kernel.cu\\n\\t$(NVCC) $(NVCCFLAGS) -o kernel src/kernel.cu\\n' > Makefile; fi"
        }
        PadTemplate::Node => {
            "if [ ! -f package.json ]; then npm init -y >/dev/null; fi && \
             if [ ! -f index.mjs ]; then printf 'console.log(\"hello from colab scratchpad\");\\n' > index.mjs; fi"
        }
        PadTemplate::Python => {
            "if [ ! -d .venv ]; then uv venv .venv; fi && \
             if [ ! -f main.py ]; then printf 'print(\"hello from colab scratchpad\")\\n' > main.py; fi"
        }
    };
    build_pad_run_shell_cmd(body, if sub.is_empty() { None } else { Some(&sub) }, false)
}
