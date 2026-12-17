# Colab CLI for Windows

Run Python on Google Colab GPUs/TPUs, mount SSH tunnels into Cursor or VS Code, cross-compile Linux/CUDA & Windows binaries on a remote scratchpad, and stream 100% in-RAM LLM chat from PowerShell. Native Windows **x64** (`colab.exe`) and **ARM64** (`colab-arm64.exe`) releases ship as standalone single-file Rust binaries—no WSL or local Python environment required.

[![Latest release](https://img.shields.io/github/v/release/dedsecorg/colab-cli-rs?label=release)](https://github.com/dedsecorg/colab-cli-rs/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/dedsecorg/colab-cli-rs/ci.yml?branch=main&label=CI)](https://github.com/dedsecorg/colab-cli-rs/actions/workflows/ci.yml)
[![Apache 2.0 license](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Sponsors](https://img.shields.io/github/sponsors/dedsecorg?style=flat&logo=githubsponsors&color=ea4aaa)](https://github.com/sponsors/dedsecorg)

**[Download `colab.exe` (Windows x64)](https://github.com/dedsecorg/colab-cli-rs/releases/latest/download/colab.exe)** · **[Download `colab-arm64.exe` (Windows ARM64)](https://github.com/dedsecorg/colab-cli-rs/releases/latest/download/colab-arm64.exe)** · [ZIP archives & SHA-256 checksums](https://github.com/dedsecorg/colab-cli-rs/releases/latest)

Docs: [Runtime allocation guide](docs/allocator.md) · [Architecture & security](docs/architecture.md) · [Operator skill (`SKILL.md`)](SKILL.md)

## Get started

Install via **WinGet** (selects `x64` or `arm64` and links `colab` onto your `PATH` automatically), or download the standalone binary for your architecture and place it as `colab.exe` in a folder on your `PATH` such as `$env:USERPROFILE\.local\bin`:

```powershell
winget install dedsecorg.ColabCli
```

Upgrade in place or enable persistent background auto-updates directly from **GitHub Releases** (with SHA-256 + Windows `MZ` PE verification). Even on WinGet portable installs, `colab update` and `colab update auto on` resolve the WinGet symlink and update the underlying binary directly from GitHub Releases so you receive new features and security fixes immediately without waiting on WinGet catalog review queues:

```powershell
colab update
colab update auto on
```

If you are running `colab.exe` directly from a download folder, use `.\colab.exe` in place of `colab`:

```powershell
colab version
colab whoami
colab new --gpu T4 -s dev
'import torch; print(torch.cuda.get_device_name(0))' | colab exec -s dev
colab stop -s dev
```

`whoami` opens Google sign-in on first use. GPU/TPU availability and quota depend on your account. Omit `--gpu T4` to request a CPU runtime. Use `colab sessions` to list active assignments, `colab status -s dev` to inspect hardware and kernel state, `colab usage` to check compute units, and `colab stop --all` to release all active runtimes.

## Hardware selection and fallback order

```powershell
colab new --gpu 'A100,L4,T4' --retries 0 -s dev
colab new --tpu 'v6e1,v5e1' --wait 120 -s tpu-dev
```

`new` (alias `start`), `run`, and `ssh` accept an ordered accelerator fallback chain (`T4`, `L4`, `G4`, `A100`, `H100` for `--gpu`; `v5e1`, `v6e1` for `--tpu`), plus `--high-mem` on CPU, T4, and A100. Use `--retries 0` for a single attempt per target or `--wait <SECONDS>` to keep polling transient capacity errors within a time budget. See the [runtime allocation guide](docs/allocator.md) for retry semantics and HTTP status handling.

## Work with a runtime

- **Single-WebSocket Python & notebook execution (`colab exec`).** Run `colab exec -s dev -f analysis.ipynb`, `colab exec -s dev -f script.py`, or pipe Python via stdin. Kernel state persists across invocations. Preflight probing and code execution share a single `TCP_NODELAY` WebSocket stream with rotated UUIDv4 `session_id` handshakes to avoid stale-connection stalls, propagate CPython `SystemExit` codes accurately, and intercept PNG/JPEG plots (`--output-image plot.png` or inline Kitty terminal graphics).
- **Interactive REPL & ephemeral jobs (`colab repl`, `colab run`).** Use `colab repl -s dev` for an interactive remote prompt, or `colab run --gpu T4 train.py --epochs 5` to allocate a fresh VM, forward script arguments and exit status (with CLI diagnostics isolated on `stderr` and script output on `stdout`), and tear down the VM automatically unless `--keep` is passed.
- **Remote files, packages & Drive (`ls`, `upload`, `download`, `edit`, `rm`, `install`, `drivemount`).** `upload` streams large payloads in `4 MiB` chunks (up to `512 MiB`). `edit` opens a remote file in your local Windows editor (`%EDITOR%` or `notepad.exe`) and syncs changes back on save. `install` prefers `uv pip install --system` with automatic `pip` fallback. `colab url -s dev --open` attaches the Colab browser UI to an existing CLI session.
- **Structured execution history (`colab log`).** Export session transcripts as Jupyter notebooks (`colab log -s dev -o history.ipynb`), Markdown (`.md`), plain text (`.txt`), or JSON Lines (`.jsonl`). Omit `-s` with `-o` to export recorded history across all sessions.

![FP16 matrix multiplication throughput measured on a Colab Tesla T4](docs/t4_benchmark.png)

## Connect Cursor or VS Code over SSH

Use a local OpenSSH client and an Ed25519 or ECDSA key (`~/.ssh/id_ed25519` or `~/.ssh/id_ecdsa`). Run one-shot remote commands with `colab ssh -s dev -- nvidia-smi`. For Cursor or VS Code Remote-SSH, add this entry to `$env:USERPROFILE\.ssh\config` and adjust the executable path:

```sshconfig
Host colab-t4
    User root
    HostName colab-runtime
    ProxyCommand "C:/Users/<YOU>/.local/bin/colab.exe" ssh --proxy-mode -s cursor-gpu --gpu T4
```

Connect to `colab-t4` and open `/content`. The proxy allocates a T4 runtime automatically if `cursor-gpu` is not running, refreshes expired proxy tokens transparently, and cleans up child tunnel processes on disconnect. Add `--rm` to release the Colab VM automatically when the SSH session closes.

## Interactive and one-shot LLM chat (`colab chat`)

Stream multi-turn completions from any OpenAI-compatible inference server (`llama-server`, `vLLM`, `sglang`, `Ollama`) running on a Colab GPU runtime or local/custom endpoint. Conversation history is kept **100% in RAM** and wiped automatically on exit—nothing touches disk unless you explicitly trigger `/save`, `/transcript`, or `Alt+S`.

```powershell
# Interactive session selector + automatic background SSH port-forward (127.0.0.1:9931)
colab chat

# Connect to a specific Colab session and custom remote loopback port
colab chat -s my-gpu --remote-port 8080 --temperature 0.2

# Resume a saved checkpoint, toggle thinking/web modes, or attach live package/repo docs in RAM
colab chat --resume
colab chat --endpoint 127.0.0.1:8080 --think hide
colab chat --web -p "Summarize @gh:ggml-org/llama.cpp/README.md#L1-L40"
colab chat -p "Compare APIs in @crate:tokio, @docs:anyhow::Error, @pypi:httpx, and @npm:zod"

# Single-shot streamed query with inline @file context expansion
colab chat -p "Review error handling in @src/ssh.rs and suggest improvements"
```

### Context pinning, inline `@` mentions & web tools

- **Inline `@file` & `@folder` mentions (Tab autocomplete):** Reference workspace files or directories anywhere in a prompt (e.g., `Compare @src/client.rs with @src/runtime.rs` or `Audit @src/`). Directory expansion skips `.git`, `target`, `node_modules`, lockfiles, symlinks, and binary files while enforcing `--max-attach-bytes` (default `65536`).
- **Pinned KV-prefix directory (`.colab/context` or `--preset-dir <DIR>`):** Up to `16 KiB` of UTF-8 reference files are loaded in deterministic sorted order at token `0` of the system message so prefix-caching backends (`cache_prompt: true`) reuse precomputed GPU KV tensors across turns without re-prefill overhead (`--no-preset` disables). A `95%` live context guard auto-trims oldest turn pairs while preserving token-0 pinned context.
- **In-RAM remote mentions & SSRF-hardened `/web` tools:** Expand `@gh:owner/repo/path#L10-L50`, `@crate:name[@ver]`, `@docs:crate[::Item]`, `@pypi:pkg[@ver]`, `@npm:pkg[@ver]`, or `@https://docs.rs/tokio` directly in RAM with provenance tracking (`/sources`, `/note`), or pass `--web` (`/web on`) to grant tool-capable (`--jinja`) servers read-only `gh_view`, `web_read`, and `web_search` tools protected by DNS-pinned per-hop redirect validation.

### Keyboard shortcuts & slash commands

| Key / Command | Action |
| :--- | :--- |
| `Enter` | Send prompt (auto-detects multi-line `Ctrl+V` paste bursts and inserts newlines instead of submitting line-by-line) |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+J` / trailing `\` | Insert a newline inside the multi-line prompt buffer |
| `Tab` | Autocomplete `@file` / `@folder` paths and `/slash` commands |
| `Ctrl+Shift+Delete` (or `Alt+Delete`) | Clear the current multi-line prompt draft |
| `Ctrl+A` (single / double tap) | Single tap copies current prompt draft (or last sent prompt when empty); double tap copies the full Markdown transcript |
| `Alt+S` | Save a resumable Markdown checkpoint to `.colab/transcripts/latest.md` |
| `Alt+C` (single / double tap) | Single tap copies the last fenced code block (or full reply); double tap copies the full last reply |
| `Ctrl+C` (during streaming) | Abort generation immediately; keeps partial text visible as `[removed from model context]` while dropping it from active model context |
| `2x Ctrl+C` (at prompt, within 1.5s) | Exit chat, wipe in-RAM history, and close any managed SSH tunnel |
| `/save [--full] <path>` | Write the last fenced code block (or `--full` reply) to `<path>` |
| `/copy [code\|reply\|prompt\|all]` | Copy last code block, last reply, last prompt, or full transcript to clipboard |
| `/ctx` / `/pinned` | Inspect live context window saturation, token breakdown (Pinned KV vs System vs Chat vs Tool schemas), and pinned files |
| `/web [on\|off] [--save]` | Toggle autonomous read-only GitHub & web tools (`gh_view`, `web_read`, `web_search`); `--save` persists in `settings.json` |
| `/sources` / `/note <S#> <0-3> [note]` | List in-RAM fetched sources with SPDX licenses and salience scores (`2+` survives rolling context auto-trim as a breadcrumb) |
| `/think [on\|hide\|off] [--save]` | Stream live dim `[thinking]` deltas (`on`), collapse to a compact counter (`hide`), or disable thinking (`off`) |
| `/transcript [name]` / `/resume [name]` / `/history [n\|all]` | Save or reload a structured Markdown checkpoint in `.colab/transcripts/` |
| `/endpoint [host:port]` / `/retry` | Hot-swap to a local or external OpenAI-compatible server mid-chat (preserving all in-RAM turns) and retry |
| `/system <text>` / `/clear` | Update the system prompt (preserving token-0 pinned prefix) or clear conversation turns |
| `/pad ...` / `/win ...` / `/dev ...` | Control the remote Linux/CUDA scratchpad, local `.colab/pad` Windows runner, and per-hop developer telemetry |
| `/update [status\|check\|now\|auto <on\|off>\|winget]` | Check GitHub Releases, self-update `colab.exe` in place with SHA-256 verification, or toggle persistent background auto-updates |

## Remote Linux/CUDA scratchpad & Windows cross-compile (`colab pad` & `/pad`)

Pre-warms official prebuilt **Rust** (`rustup minimal` + `cargo-binstall`), **Zig** (`zig` + `zig cc`), **C/CUDA** (`gcc`/`nvcc`), **Node/npm**, **Python/`uv`**, and **Git** on `/content/scratch/work` without source compilation, synced cleanly with local `.colab/pad/`:

```powershell
colab pad status
colab pad use zig@latest rust@1.89.0
colab pad init rust fast-tool
colab pad add crate:rayon binstall:ripgrep
colab pad run --win --pull cargo build --release
```

- **Dual-architecture Windows cross-compilation (`--win --pull`):** Automatically targets your host Windows architecture (`x86_64-pc-windows-gnu` on `x64`, `aarch64-pc-windows-gnu` on `ARM64`) via `zig-cc-win` / `zig-cxx-win` (override anytime with `COLAB_PAD_WIN_ARCH=x64|arm64`) and pulls clean sources plus `.exe` and `.dll` (`cdylib` / `-shared`) artifacts back to `.colab/pad/`.
- **Adaptive scratchpad transport (`COLAB_PAD_TRANSPORT`):** Defaults to `auto` (reusing a live loopback SSH mux bridge when available, or executing directly over the persistent Jupyter kernel transport with TTL-cached embedded controller verification). Force a transport via `COLAB_PAD_TRANSPORT=bridge|kernel|ssh`.
- **Local Windows execution & stream controls (`/win`, `/emoji`, `/hops`):**
  - `/win [status|on|off|run|pull|push|timeout]` (`--save`, `COLAB_WIN_EXEC=0|1`): Opt-in local execution inside `.colab/pad` (default: `off` until enabled via `/win on` or `COLAB_WIN_EXEC=1`), with bidirectional sync and a 5-minute Colab runtime keepalive (`COLAB_KEEPALIVE=0` to disable).
  - `/emoji [on|off] [--save]` (`COLAB_EMOJI=0|1`): Strips emojis and pictographs across live SSE streams, clipboard copies, and saved transcripts (default: `off` / filtered).
  - `/hops [unlimited|<N>] [--save]` (`COLAB_TOOL_HOPS=unlimited|<N>`): Sets the per-turn autonomous tool-call round limit (default: `unlimited`; press `Ctrl+C` anytime to abort).
  - **Command chaining:** Chain slash commands on one line with `;` or `&&` (`/transcript t1; /clear; /resume t1`) and separate mixed slash commands and chat prompts with `;;`.

## Developer mode for coding agents (`colab dev` & `/dev`)

Inspect live bridge state, emit per-hop tool latency telemetry inside `colab chat --dev`, or drive headless remote Linux/CUDA builds and local Windows execution with structured `--json` output and exact exit-code propagation:

```powershell
colab dev status --json
colab dev -s my-gpu --json exec --win --pull cargo build --release
colab dev --json win --root cargo test
```

Inside `colab chat`, use `/dev [status|on|off]` (`--save` or `$env:COLAB_DEV='1'`) for per-hop transport/timing logs, or `/dev root [on|off]` (`--save` or `$env:COLAB_DEV_ROOT='1'`) to permit `win_exec(root=true)` and `/win run --root` against the repository workspace root.

## Self-update & shell completions (`colab update` & `colab completions`)

`colab update` tracks **GitHub Releases** directly rather than waiting on package-manager moderation queues. Every update selects the host-architecture binary (`colab.exe` on `x86_64`, `colab-arm64.exe` on `aarch64`), streams into a staged temp file, verifies the Windows `MZ` PE header, byte length, and 64-character `.sha256` digest before activation, resolves WinGet `Links\colab.exe` symlinks to the underlying portable binary, and swaps atomically with automatic `.old` backup cleanup on subsequent runs:

```powershell
# Check or install the latest verified GitHub Release in place
colab update --check
colab update
colab update --target v0.5.7 --force

# Inspect status or enable persistent background auto-updates (~/.config/colab-cli/settings.json)
colab update status --json
colab update auto on
colab update auto off
colab update check off

# Optional: sync via WinGet catalog once a release is published in microsoft/winget-pkgs
colab update --winget
```

- **Stream-safe background hook:** Periodic 6-hour checks and background auto-updates automatically skip `--json` invocations, `completions`, `ssh --proxy-mode`, and one-shot `ssh -- <cmd>` commands so stdio tunnels, agent pipelines, and completion loaders remain clean.

### PowerShell tab completions (`colab completions`)

Generate tab-completion scripts for `powershell`, `bash`, `zsh`, `fish`, or `elvish`:

```powershell
# Enable completions in the current PowerShell session
colab completions powershell | Out-String | Invoke-Expression

# Persist UTF-8 completions across all PowerShell hosts ($PROFILE.CurrentUserAllHosts)
$prof = $PROFILE.CurrentUserAllHosts
if (!(Test-Path $prof)) { New-Item -ItemType File -Path $prof -Force | Out-Null }
Add-Content -Encoding utf8 -Path $prof -Value "`nif (Get-Command colab -ErrorAction SilentlyContinue) { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new(`$false); colab completions powershell | Out-String | Invoke-Expression }"
```

## Authentication, environment variables & agent docs

- **Browser OAuth2 (default):** Uses a local PKCE loopback callback and stores tokens in Windows Credential Manager (bounded `2560`-byte payloads with cross-process refresh locking). Set `$env:COLAB_NO_BROWSER = '1'` for headless copy-paste sign-in, or pass `-c path\to\client_secret.json` for a custom desktop OAuth client.
- **Application Default Credentials (`--auth=adc`):** Reads authorized-user credentials from `GOOGLE_APPLICATION_CREDENTIALS` or `%APPDATA%\gcloud\application_default_credentials.json`.
- **Tunnel vs. Public API:** Uses the Colab Tunnel API by default. Pass `--public-api` (with `COLAB_QUOTA_PROJECT` if applicable) for `colaboratory.googleapis.com`, or `--no-public-api` to force the Tunnel API.

### Environment variables

| Variable | Purpose |
| :--- | :--- |
| `COLAB_AUTO_UPDATE` / `COLAB_UPDATE_CHECK` | Override persistent background auto-update (`0\|1`) or periodic 6-hour release checks (`0\|1`) |
| `COLAB_UPDATE_URL` | Override the GitHub Releases API endpoint used by `colab update` |
| `COLAB_PAD_WIN_ARCH` | Override `--win` cross-compile target architecture (`x64` or `arm64`; defaults to host architecture) |
| `COLAB_PAD_TRANSPORT` | Select scratchpad execution transport (`auto`, `bridge`, `kernel`, or `ssh`) |
| `COLAB_KEEPALIVE` | Enable/disable the 5-minute background Colab session keepalive (`1` default, `0` disables) |
| `COLAB_WIN_EXEC` / `COLAB_WIN_TIMEOUT` | Enable local `.colab/pad` tool execution (`0\|1`, default `0`) and command timeout in seconds |
| `COLAB_DEV` / `COLAB_DEV_ROOT` | Enable per-hop Developer Mode telemetry (`0\|1`) or workspace-root local execution (`0\|1`) |
| `COLAB_EMOJI` / `COLAB_TOOL_HOPS` | Toggle emoji/pictograph output (`0\|1`, default `0`) or tool-call round limit (`unlimited` or `<N>`) |
| `COLAB_PRESET_DIR` | Default pinned token-0 KV-prefix context directory when `.colab/context` is absent |
| `COLAB_NO_BROWSER` | Use copy-paste OAuth2 authorization flow instead of launching a local browser (`1`) |
| `COLAB_CLI_PUBLIC_API` / `COLAB_QUOTA_PROJECT` | Default to the Colab Public API (`true\|false`) and set the GCP quota project |
| `COLAB_CLI_ASSIGN_RETRIES` | Default retry count per accelerator target during runtime allocation |

### Bundled docs for coding agents

`colab readme` prints this bundled README and `colab skill` prints the bundled Colab operator skill directly from the binary. To export the operator skill into a Cursor workspace:

```powershell
$skillDir = '.cursor/skills/colab-operator'
New-Item -ItemType Directory -Force $skillDir | Out-Null
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
colab skill | Set-Content -Encoding utf8 (Join-Path $skillDir 'SKILL.md')
```

## Build from source

```powershell
git clone https://github.com/dedsecorg/colab-cli-rs.git
cd colab-cli-rs
cargo build --release --locked
.\target\release\colab.exe version
```

CI and release workflows build, lint (`clippy -D warnings`), and test natively on Windows **x64** (`x86_64-pc-windows-msvc`) and **ARM64** (`aarch64-pc-windows-msvc`).

## License

An unofficial Rust port of [Google Colab CLI](https://github.com/googlecolab/google-colab-cli). Licensed under [Apache 2.0](LICENSE). See [NOTICE](NOTICE) for attribution.
