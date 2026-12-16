# Colab CLI for Windows

Run Python on Google Colab, move files, and connect over SSH from PowerShell. Native Windows **x64** (`colab.exe`) and **ARM64** (`colab-arm64.exe`) releases ship as standalone single-file binaries that run without WSL or a local Python environment.

[![Latest release](https://img.shields.io/github/v/release/dedsecorg/colab-cli-rs?label=release)](https://github.com/dedsecorg/colab-cli-rs/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/dedsecorg/colab-cli-rs/ci.yml?branch=main&label=CI)](https://github.com/dedsecorg/colab-cli-rs/actions/workflows/ci.yml)
[![Apache 2.0 license](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Sponsors](https://img.shields.io/github/sponsors/dedsecorg?style=flat&logo=githubsponsors&color=ea4aaa)](https://github.com/sponsors/dedsecorg)

**[Download `colab.exe` (Windows x64)](https://github.com/dedsecorg/colab-cli-rs/releases/latest/download/colab.exe)** · **[Download `colab-arm64.exe` (Windows ARM64)](https://github.com/dedsecorg/colab-cli-rs/releases/latest/download/colab-arm64.exe)** · [ZIP archives & SHA-256 checksums](https://github.com/dedsecorg/colab-cli-rs/releases/latest)

## Get started

Install via **WinGet** (recommended — selects `x64` or `arm64` and places `colab` on your `PATH` automatically), or download the binary for your architecture and save it as `colab.exe` in a folder on your `PATH` such as `$env:USERPROFILE\.local\bin`:

```powershell
winget install dedsecorg.ColabCli
```

To upgrade an existing installation in place (with SHA-256 + Windows PE verification) or enable automatic background updates:

```powershell
colab update
colab update auto on
```

If you’re running `colab.exe` directly from a download folder, use `.\colab.exe` in place of `colab`.

```powershell
colab version
colab whoami
colab new --gpu T4 -s dev
'import torch; print(torch.cuda.get_device_name(0))' | colab exec -s dev
colab stop -s dev
```

`whoami` opens Google sign-in on first use. GPU availability and quota depend on your account. Omit `--gpu T4` to request a CPU runtime. Use `colab sessions` to see active assignments and `colab usage` to check compute units.

## Choose hardware and fallback order

```powershell
colab new --gpu 'A100,L4,T4' --retries 0 -s dev
colab new --tpu 'v6e1,v5e1' --wait 120 -s tpu-dev
```

`new`, `run`, and `ssh` can use an ordered accelerator list when creating a runtime. Use `--retries 0` for one attempt per target or `--wait` to keep polling within a time budget. The [runtime allocation guide](https://github.com/dedsecorg/colab-cli-rs/blob/main/docs/allocator.md) explains retries, High-RAM, and how to read allocation errors.

## Work with a runtime

- **Run Python or notebooks.** Use `colab exec -s dev -f analysis.ipynb` in an existing session or `colab repl -s dev` for an interactive prompt. `exec` also accepts Python from stdin and can save a plot with `--output-image`.
- **Run a script on a fresh VM.** `colab run --gpu T4 train.py --epochs 5` forwards script arguments and the exit code. It releases the VM when the script finishes unless you pass `--keep`.
- **Work with remote files.** Use `ls`, `upload`, `download`, `edit`, and `rm`. Use `install` to add Python packages and `drivemount` to mount Google Drive with browser consent.
- **Keep an execution record.** `colab log -s dev -o history.ipynb` exports session history as a notebook. Markdown, plain text, and JSON Lines are also supported. Omit `-s` with `-o` to export recorded history across sessions. Run `colab <command> --help` for flags and examples of accepted arguments.

![FP16 matrix multiplication throughput measured on a Colab Tesla T4](docs/t4_benchmark.png)

## Connect Cursor or VS Code over SSH

Use a local OpenSSH client and an Ed25519 or ECDSA key. To run a command on an existing session, use `colab ssh -s dev -- nvidia-smi`. For Remote-SSH, add this entry to `$env:USERPROFILE\.ssh\config` and adjust the executable path:

```sshconfig
Host colab-t4
    User root
    HostName colab-runtime
    ProxyCommand "C:/Users/<YOU>/.local/bin/colab.exe" ssh --proxy-mode -s cursor-gpu --gpu T4
```

Connect to `colab-t4` and open `/content`. The proxy requests a T4 runtime if the session is absent. Add `--rm` to request teardown on disconnect. OpenSSH applies its usual host-key checks, and a replacement runtime may present a new key.

## Authentication and API access

- **Browser sign-in.** The default OAuth flow uses a local callback with PKCE and saves credentials in Windows Credential Manager. Set `$env:COLAB_NO_BROWSER = '1'` for the bundled client’s copy-paste flow. For a custom desktop OAuth client, use `-c path\to\client_secret.json` with the local callback.
- **Application Default Credentials.** Pass `--auth=adc` to use an authorized-user credential file from `GOOGLE_APPLICATION_CREDENTIALS` or `%APPDATA%\gcloud\application_default_credentials.json`.
- **Public API access.** The Tunnel API is the default. If you use `--public-api`, you can set `COLAB_QUOTA_PROJECT` for the quota project. If Google denies access, use `--no-public-api` to select the Tunnel API.

## Docs for coding agents

`colab readme` prints the bundled README. `colab skill` prints the upstream operator guide, which includes setup instructions for Google’s Python CLI. If you already have `colab.exe` installed, you can use the command examples directly. To add the guide to a Cursor project, run:

```powershell
$skillDir = '.cursor/skills/colab-operator'
New-Item -ItemType Directory -Force $skillDir | Out-Null
colab skill | Set-Content -Encoding utf8 (Join-Path $skillDir 'SKILL.md')
```

## Build from source

```powershell
git clone https://github.com/dedsecorg/colab-cli-rs.git
cd colab-cli-rs
cargo build --release --locked
.\target\release\colab.exe version
```

The CI and release workflows build and test natively on Windows **x64** (`x86_64-pc-windows-msvc`) and **ARM64** (`aarch64-pc-windows-msvc`).

## License

An unofficial Rust port of [Google Colab CLI](https://github.com/googlecolab/google-colab-cli). Licensed under [Apache 2.0](LICENSE). See [NOTICE](NOTICE) for attribution.

### Interactive LLM Chat (`colab chat`)

Stream multi-turn completions directly from an OpenAI-compatible inference server (such as llama-server, vLLM, or sglang) running on a Colab GPU runtime or local loopback port. Conversation history is kept **100% in RAM** and cleared automatically on exit - nothing is written to disk unless you explicitly run /save.

```powershell
# Interactive session selector + automatic background SSH port-forward (127.0.0.1:9931)
colab chat

# Connect to a specific Colab session and custom remote loopback port
colab chat -s my-gpu --remote-port 8080 --temperature 0.2

# Resume a saved transcript or connect directly to a custom/local endpoint
colab chat --resume
colab chat --endpoint 127.0.0.1:8080 --resume
colab chat --think hide
colab chat --web
colab chat -p "Summarize @gh:ggml-org/llama.cpp/README.md#L1-L40"
colab chat -p "Check features and APIs in @crate:tokio, @docs:anyhow::Error, @pypi:httpx, and @npm:zod"

# Single-shot streamed query with inline @file context expansion
colab chat -p "Review error handling in @src/ssh.rs and suggest improvements"
```

#### Context Pinning & Inline @ Mentions
- **Inline @file & @folder Mentions (Tab Autocomplete):** Reference local files or directories anywhere in a message (e.g., Compare @src/client.rs with @src/runtime.rs or Summarize @src/). Press Tab after @ to autocomplete paths. Directory expansion automatically skips .git, target, node_modules, lockfiles, symlinks, and binary files while enforcing a per-turn byte cap (--max-attach-bytes, default 65536).
- **Pinned KV-Prefix Directory (.colab/context or --preset-dir <DIR>):** If .colab/context exists in your workspace (up to 16 KiB of UTF-8 reference files), colab chat loads its files in deterministic sorted order at token 0 of the system message so prefix-caching servers (cache_prompt: true) reuse precomputed GPU KV tensors across turns with zero re-prefill latency. Pass --no-preset to disable.

#### Keyboard Shortcuts & Slash Commands

| Key / Command | Action |
| :--- | :--- |
| Enter | Send prompt (auto-detects multi-line Ctrl+V clipboard paste bursts and inserts newlines instead of submitting line-by-line) |
| Shift+Enter / Alt+Enter / Ctrl+J / trailing \ | Insert a newline inside the unified multi-line prompt buffer |
| Tab | Autocomplete @file / @folder paths and /slash commands |
| Ctrl+Shift+Delete (or Alt+Delete) | Clear the entire multi-line prompt draft |
| Ctrl+A (single / double tap) | Single tap copies current prompt draft (or last sent prompt when empty); double tap copies the full Markdown session transcript |
| Alt+S | Save a resumable Markdown session checkpoint to .colab/transcripts/latest.md (zero disk writes unless triggered) |
| Alt+C (single / double tap) | Single tap copies the last fenced code block (or full reply); double tap copies the full last reply |
| Ctrl+C (during streaming) | Abort generation immediately; keeps partial text visible in transcript marked [removed from model context] while dropping it from active model context |
| 2x Ctrl+C (at prompt, <= 1.5s) | Exit chat, wipe in-RAM history, and close the background SSH tunnel |
| /save [--full] <path> | Write the last fenced code block (or --full reply) to <path> |
| /copy [code\|reply\|prompt\|all] | Copy last code block, last reply, last prompt, or full transcript to clipboard |
| /ctx | Show live context window bar, token breakdown (Pinned KV vs System vs Chat turns), and auto-trim stats |
| /web [on\|off] [--save] | Toggle autonomous read-only GitHub & web lookup tools (`gh_view`, `web_read`, `web_search`); `--save` persists in `~/.config/colab-cli/settings.json` |
| /sources | List in-RAM session sources (`[S1]..[Sn]`), SPDX licenses, salience scores (`0..3`), and notes |
| /note <S#> <0-3> [note] | Score or annotate a fetched source in RAM (`0`=unused, `2+`=retained as breadcrumb across context auto-trim) |
| /think [on\|hide\|off] [--save] | Stream live dim `[thinking]` reasoning (`on`), collapse to a compact counter (`hide`), or disable model thinking (`off`); `--save` persists in `~/.config/colab-cli/settings.json` |
| /transcript [name] / /resume [name] / /history [n\|all] | Save or reload a structured Markdown transcript in .colab/transcripts/ (preserves active vs removed turns) |
| /endpoint [host:port] / /retry | Hot-swap to a local or external OpenAI-compatible server mid-chat (carrying all in-RAM turns over) and retry an interrupted prompt |
| /pinned / /system <text> / /clear | Inspect pinned KV-prefix stats, update system prompt (preserving token-0 prefix), or reset conversation turns |
| /update [status\|check\|now\|auto <on\|off>\|winget] | Check GitHub Releases, self-update `colab.exe` with SHA-256 verification, or toggle persistent background auto-updates in `settings.json` |

### Remote Linux/CUDA Coding Scratchpad (`colab pad` & `/pad`)

Pre-warms official prebuilt **Rust** (`rustup minimal` + `cargo-binstall`), **Zig** (`zig` + `zig cc`), **C/CUDA** (`gcc`/`nvcc`), **Node/npm**, **Python/`uv`**, and **Git** in the background on `/content/scratch/work` without source compilation, mapped cleanly to local `.colab/pad/`:

```powershell
colab pad status
colab pad use zig@latest rust@1.85.0
colab pad init rust fast-tool
colab pad add crate:rayon binstall:ripgrep
colab pad run --win --pull cargo build --release
```

### Local Windows Execution & Plain-Text Emoji Filter

- /win [on|off] [--save] (or /pad win, env COLAB_WIN_EXEC=0|1): lets the model pull cross-compiled .exe artifacts and execute commands natively on the local host inside .colab/pad via win_exec with bidirectional sync_from_pad / sync_to_pad sync and a 5-minute Colab runtime keepalive (COLAB_KEEPALIVE=0 to disable; win_exec default: off until enabled via /win on or COLAB_WIN_EXEC=1).
- /emoji [on|off] [--save] (env COLAB_EMOJI=0|1): strips emojis and pictographs across live SSE [thinking] / model> streams, clipboard copies, and saved transcripts (default: off / filtered).
- /hops [unlimited|<N>] [--save] (env COLAB_TOOL_HOPS=unlimited|<N>): configures the per-turn autonomous tool-call round limit (default: unlimited; press Ctrl+C anytime to abort an active turn).
- **Multi-command chat batching & /win suite**: paste multi-line slash/prompt sequences together, chain slash commands on one line with ; or && (/transcript t1; /clear; /resume t1), separate arbitrary commands/prompts with ;;, and run local .colab/pad tasks via /win [status|on|off|run|pull|push|timeout]. Cross-compiled Windows .dll (cdylib / -shared) and .exe artifacts sync automatically.

### Developer Mode (`colab dev` & `/dev`)

Inspect live multiplexed bridge state, emit per-hop tool latency telemetry inside `colab chat --dev`, or drive headless Linux/CUDA builds and local Windows execution with `--json` output for coding agents:

```powershell
colab dev status --json
colab dev -s my-gpu --json exec --win --pull cargo build --release
colab dev --json win --root cargo test
```

Inside `colab chat`, run `/dev [status|on|off]` (`--save` or `$env:COLAB_DEV='1'`) for per-hop transport/timing logs, or `/dev root [on|off]` (`--save` or `$env:COLAB_DEV_ROOT='1'`) to permit `win_exec(root=true)` and `/win run --root` against the repository workspace root.

### Self-Update & Persistent Auto-Update (`colab update` & `/update`)

Keep `colab.exe` current directly from GitHub Releases without reinstalling manually. Every download selects the matching host-architecture asset (`colab.exe` on `x86_64`, `colab-arm64.exe` on `arm64`), streams into a staged temporary file, validates the Windows `MZ` PE header and 64-character `.sha256` digest before activation, resolves WinGet `Links\colab.exe` symlinks to their real binary target, and swaps atomically via `.exe.old` rollback with automatic `.old.<pid>` backup cleanup:

```powershell
# Check or install the latest verified release in place
colab update --check
colab update
colab update --target v0.5.3 --force
colab update --winget

# Inspect settings or toggle persistent background auto-updates (~/.config/colab-cli/settings.json)
colab update status --json
colab update auto on
colab update auto off
colab update check off
```

- **Environment overrides:** `COLAB_AUTO_UPDATE=0|1` overrides `auto_update`, `COLAB_UPDATE_CHECK=0|1` overrides periodic 6-hour release checks, and `COLAB_UPDATE_URL` overrides the release metadata endpoint.
- **Stream-safe background hook:** Periodic 6-hour checks and background auto-updates automatically skip `ssh --proxy-mode`, one-shot `ssh -- <cmd>`, `dev --json`, and `completions` invocations so stdio tunnels, shell scripts, and machine-parsed JSON outputs stay clean.
- **In-chat control:** Run `/update`, `/update check`, `/update now [--force]`, `/update auto <on|off|toggle>`, or `/update winget` inside `colab chat`.

### PowerShell Shell Completions (`colab completions`)

Generate tab-completion scripts for PowerShell (`powershell`), `bash`, `zsh`, `fish`, or `elvish`:

```powershell
# Enable completions in the current PowerShell session
colab completions powershell | Out-String | Invoke-Expression

# Persist completions across sessions in your PowerShell $PROFILE
if (!(Test-Path $PROFILE)) { New-Item -ItemType File -Path $PROFILE -Force | Out-Null }
Add-Content -Path $PROFILE -Value "`nif (Get-Command colab -ErrorAction SilentlyContinue) { colab completions powershell | Out-String | Invoke-Expression }"
```
