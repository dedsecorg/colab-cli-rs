---
name: colab-operator
description: Operate Google Colab environments via the `colab` CLI. Use when asked to create, attach to, or manage CPU, GPU or TPU sessions across single or multiple Google accounts, inspect runtime specs/usage, manage OS-keyring `userdata` secrets, run Python/shell on a remote Colab VM, sync files, automate environment setup (packages, auth, Drive), or export session history.
---

# Skill: Colab Session Operator

Operate Google Colab environments via the `colab` CLI: provision or attach to CPU, GPU or TPU sessions across one or multiple Google accounts, inspect runtime specs and compute-unit usage, inject OS-keyring `userdata` secrets, run Python/shell on the VM, sync files, and capture work as notebooks.

## Installation

On Windows (native Rust single-file binaries for `x64` (`colab.exe`) and `ARM64` (`colab-arm64.exe`)), install via `winget install dedsecorg.ColabCli` (selects `x64` or `arm64` automatically), or upgrade in place directly from GitHub Releases anytime with `colab update` / `colab update auto on` (resolves WinGet portable symlinks automatically so updates are never delayed by WinGet catalog queues). On other platforms without the native binary, the upstream Python CLI can be acquired via `uv tool install google-colab-cli` or `pip install google-colab-cli`.

## When to activate
- Creating, attaching to (`colab attach`), or managing CPU, GPU or TPU sessions (including multi-account workflows via `-u/--user` and `colab auth`).
- Inspecting available accelerator variants/shapes (`colab specs`) or compute-unit balance and subscription tier (`colab usage`).
- Managing or injecting encrypted OS-keyring secrets (`colab secret` / `colab auth secret` / `userdata`) into remote kernels.
- Running Python or shell on a remote Colab VM.
- Syncing files between local and remote.
- Automating environment setup (packages, auth, Drive).
- Exporting session history as a Jupyter notebook.

## Mental model (read this first)
- **A session == a live Jupyter kernel on a rented VM.** `colab new` allocates a billable VM; `colab attach` adopts an already-running remote VM (such as an active browser notebook) and binds its live Python kernel; `colab stop` (or `colab stop --all`) releases it. Sessions stay alive as long as the kernel is active, with the Colab backend automatically maintaining liveness.
- **Sessions are account-owned & DPAPI-sealed.** Each local entry in `sessions.json` records its owning Google account (`account`) and seals its runtime proxy token at rest with Windows DPAPI (`CryptProtectData`). Multi-account reconciliation (`colab sessions`) only prunes stale sessions belonging to the active account so concurrent VMs across different Google accounts never clobber one another.
- **Kernel state PERSISTS across `colab exec` / `colab repl` calls in the same session.** Each invocation reattaches to the *same* kernel (using a single `TCP_NODELAY` WebSocket stream with a rotated UUIDv4 `session_id` per connection) and only closes the websocket on exit — it does **not** shut the kernel down. So imports, variables, and defined functions survive between separate `colab exec` commands (and share live memory with a browser notebook after `colab attach`). Build up state incrementally; don't re-import everything each call. (`colab stop` and `colab restart-kernel` are what actually reset it.)
- **Default working directory is `/content`.** Every `exec`/`repl`/`run` `cd`s there first; prefer absolute paths (`/content/...`) for file work. For `colab ls/rm/upload/download`, absolute `/content/...` paths work and the default `ls` path is `content` (VM root). `colab upload` automatically chunks large files (`4 MiB` chunks up to `512 MiB`).
- **`colab` is fire-and-forget.** Each command authenticates, does one thing, and exits.

## Authentication & Keyring Secrets (the #1 thing that blocks agents)
- Global flags (pass *before* or *after* subcommands): `--auth={oauth2,adc}` (default `oauth2`), `-u, --user <ALIAS|EMAIL>` (env `COLAB_USER` or `COLAB_ACCOUNT`), and `--proxy <URL>` (env `COLAB_PROXY`, supporting `http://`, `https://`, `socks5://`, `socks5h://`).
- **ADC setup** (`--auth=adc`, reliable for unattended gcloud/service environments). The Colab backends need all four scopes:
  ```bash
  gcloud auth application-default login \
      --scopes=openid,https://www.googleapis.com/auth/cloud-platform,https://www.googleapis.com/auth/userinfo.email,https://www.googleapis.com/auth/colaboratory
  ```
  Why all four: `colaboratory` and `userinfo.email` (required by `colab.research.google.com`, else 401), `openid`+`cloud-platform` (mandated by gcloud itself; it rejects scope lists missing `cloud-platform`).
- **Multi-account OAuth2 (`colab auth`)**: Stores isolated per-account tokens in Windows Credential Manager (`oauth_token` for `default`, `oauth_token:<alias>` for named profiles; bounded `2560`-byte chunks with cross-process refresh locking). Requires `~/.colab-cli-oauth-config.json` (or `-c PATH`), falling back to the bundled config.
  - **Tiered account resolution**: `-u/--user` (`COLAB_USER` / `COLAB_ACCOUNT`) > `settings.preferred_user` > `settings.last_user` > single configured account > `default`.
  - **Non-interactive `colab auth` commands (safe for agents)**:
    - `colab auth status [--json]` (or bare `colab auth`, or `colab whoami [--json]`): prints active account alias, resolution source, auth provider, email, quota project, audience, expiry, and scopes.
    - `colab test-public-api [--json]`: probes whether active credentials can reach `colaboratory.googleapis.com` (Public API) and `colab.research.google.com` (Tunnel API).
    - `colab auth list [--json]` (alias `ls`): lists all configured accounts, login status, `preferred`/`last` flags, secret counts, and tracked VM counts.
    - `colab auth switch <account> [--prefer]` & `colab auth prefer [<account>|--clear]`: switch `last_user` or pin/clear persistent `preferred_user` by alias, email, or unique prefix.
    - `colab auth token`: prints a fresh bearer token cleanly to `stdout` (background update hooks suppressed).
    - `colab auth logout [<account>] [--all]` (or `colab logout [<account>] [--all]`): signs out one or all accounts.
    - `colab init-gcp-project-for-public-api [--project <ID>] [--enable-api] [--global] [--dry-run]`: configures per-account (or `--global`) GCP `quota_project`, enables `use_public_api`, and probes `colaboratory.googleapis.com`.
  - **Interactive auth flows (require a human, do NOT run unattended from an agent)**:
    - `colab auth login [--alias <name>] [--prefer] [--no-browser]`: runs browser/copy-paste OAuth2 consent to add or refresh a CLI account profile.
    - `colab auth vm -s <name>` (or backward-compatible `colab auth -s <name>`): runs `google.colab.auth.authenticate_user()` *inside* the remote Colab VM so notebook code can call GCS/BigQuery. Do **not** confuse `colab auth vm -s <name>` (in-VM GCP creds) with CLI authentication (`colab auth status` / `colab auth login` / `gcloud`).
- **OS-Keyring Secrets & `google.colab.userdata` (`colab secret` or `colab auth secret`, aliases `secrets`, `userdata`)**:
  - Commands: `colab secret set <KEY> [<VALUE>] [--stdin] [--global]` (prefer `--stdin` from scripts/agents so values stay out of process argv), `colab secret list [--global] [--json]`, `colab secret get <KEY> [--global] [--reveal]`, `colab secret rm <KEY> [--global]` (aliases `delete`, `unset`; all subcommands also available under `colab auth secret ...`).
  - Precedence & zero-leak injection: `--env KEY=VALUE` > per-account secret (`secret:<alias>:<KEY>`) > global secret (`secret:*:<KEY>`). Effective secrets are injected in RAM via the silent non-history WebSocket setup frame into both `os.environ["KEY"]` and a closure-backed `google.colab.userdata.get("KEY")` across `exec`, `run`, and `repl` — secret values are **never** written to `history/*.jsonl` or `<basename>_output.ipynb`.

## Workflow

### Provision, Specs & Attach
- `colab specs [--json]` lists supported accelerator variants (`DEFAULT` CPU, `GPU`, `TPU`), hardware models (`CPU`, `T4`, `L4`, `G4` Blackwell, `A100`, `H100`, `V5E1`, `V6E1`), and machine shapes (`STANDARD`, `HIGH_RAM`) from `v1beta/runtimespecs` or the built-in catalog.
- `colab new -s <name>` (CPU). Add `--gpu A100` or `--tpu v6e1` for accelerators. **Always pass `-s <name>`** — an omitted name is auto-generated as a random 6-hex string, which makes later commands ambiguous. Pass `-u <account>` to allocate on a specific Google account without changing global defaults.
- Supported `--gpu`: `T4`, `L4`, `G4`, `H100`, `A100`. Supported `--tpu`: `v5e1`, `v6e1`.
- With this Rust CLI, use `--gpu A100,G4,L4,T4` or `--tpu v6e1,v5e1` for ordered fallback. Unknown accelerators are rejected. Use `--retries 0` for one attempt per target or `--wait 120` to keep polling for capacity within a time limit. These options also work with `run` and with `ssh` when it creates a runtime. `--high-mem` applies to CPU, T4, and A100.
- Accelerator availability is tier-gated; most accounts can only get CPU. Don't assume a GPU/TPU will allocate.
- **Attach to an existing remote VM (`colab attach`)**: `colab attach [<endpoint-or-prefix>] [-s <name>] [--json]` discovers active remote runtimes on the active account (auto-selecting when 1 untracked VM exists), queries `GET /api/kernels` to bind the live Python kernel (`python3` preferred by active connections and `last_activity`), and saves it under `-s <name>` (or `att-<suffix>`). Subsequent `colab exec` commands execute directly inside that live kernel.

### Execute
- **Preferred**: `colab exec -s <name> -f <script.py>` runs a local script on the remote VM (read locally, sent to the kernel — no manual upload needed), or `colab exec -s <name> -e "print(1)"` (`--code`) executes an inline Python snippet directly in RAM without creating temp files.
- **Piped code**: `echo "print(1)" | colab exec -s <name>` or `cat script.py | colab exec -s <name>`.
- **Notebooks**: `colab exec -s <name> -f nb.ipynb` runs each code cell and writes results to `<basename>_output.ipynb` next to the input. A `# @title Foo` first line labels the cell in progress output.
- **Exit status**: `colab exec` propagates exit codes with CPython semantics, matching `colab run`: uncaught exceptions exit `1`, `sys.exit()`/`sys.exit(0)` exit `0` silently, `sys.exit(N)` exits `N`, and `sys.exit("msg")` prints `msg` to `stderr` and exits `1` (the persistent IPython kernel reports `SystemExit` as an error message to stay alive, so the CLI translates it back rather than failing `sys.exit(0)` scripts like `argparse`/`unittest`). For `.ipynb` notebooks, execution stops at the first non-zero cell and still writes `<basename>_output.ipynb`. IPython `!cmd` shell escapes do **not** emit a kernel error on a non-zero shell exit — use `colab ssh -s <name> -- <cmd>` or `subprocess.run(..., check=True)` when shell exit status matters.
- **Plots/images**: PNG/JPEG outputs are intercepted. Use `--output-image <path>` on `exec`/`repl` to save to a known location (otherwise a temp path is printed). Inline terminal-image escapes are auto-suppressed when stdout isn't a TTY, so piped/captured output stays clean.
- **Shell**: run a one-shot shell command with `colab ssh -s <name> -- <cmd>`: it runs in `/content` and exits with the command's status. Output is byte-exact when stdout is piped or redirected; ssh allocates a PTY only when stdin and stdout are both terminals, so a shell tool that runs commands in a terminal should add `</dev/null` and redirect the output to a file (a pipe keeps `colab ssh`'s exit status only under `set -o pipefail`). One argument is a shell command line (quote it for pipes or globs: `colab ssh -s <name> -- 'nvidia-smi | head -5'`); several arguments are an exact argv, so pass untrusted values as separate arguments after `--` where the program accepts it (e.g. `colab ssh -s <name> -- ls -- "$f"`), never inside a shell line or a piped script. Pipe a multi-line script to `colab ssh -s <name> -- bash`. Use `colab exec` for Python code. When ssh can't work (no local `ssh` client, no `~/.ssh/id_ed25519` or `id_ecdsa` key and no `-i KEY`, a tool not on the minimal ssh environment's `PATH` such as `gcloud` or `node`, or the runtime's limited concurrent SSH connections in use, which the server answers with 429, e.g. while a person or an IDE is connected), fall back to `exec` with IPython's `!` prefix: `echo '!df -h /content' | colab exec -s <name>` (single quotes stop your local shell expanding `!`). Each `!` line runs in its own shell with no input (a command that prompts hangs), and IPython evaluates `{expr}` as Python even inside quotes and expands `$name` outside single quotes. Start a multi-line script with a `%%bash` line on line 1, use non-interactive flags such as `apt-get -y`, and never put untrusted text directly in a `%%bash` script or a `!` line (even via `{var}` or `$var`): pass it with `--env NAME=VALUE` (injected in a silent setup frame) and run `subprocess.run(["cmd", "--", os.environ["NAME"]])` from Python. For an interactive shell on the VM, a human runs `colab ssh -s <name>`.
- **Never run `colab repl`, `colab ssh` without `-- CMD`, `colab auth login`, `colab auth vm`, `colab auth -s <name>`, or `colab drivemount` interactively from an agent** — `repl`, `auth login`, `auth vm`, and `drivemount` expect a TTY/human and will hang or fail, and bare `colab ssh` with no saved session creates a billable runtime; an interactive shell is for a human. (`colab auth status`, `colab auth list`, `colab auth switch`, `colab auth prefer`, `colab auth token`, and `colab auth secret ... --stdin` are non-interactive and safe for agents; `repl` also accepts piped stdin and exits on EOF.)

### Ephemeral one-shot jobs (`colab run`)
- `colab run [--gpu T4] [--tpu v6e1] [--keep] [-s NAME] script.py [args...]` = `new` + `exec` + `stop` in one command. It provisions a fresh VM, runs the script with `sys.argv` and `__name__ == "__main__"` set like native `python script.py args`, then tears the VM down (unless `--keep`).
- **Exit codes propagate**: an uncaught exception or `sys.exit(N)` in the script makes `colab run` exit non-zero (CPython semantics: `sys.exit()`/`sys.exit(0)` → 0, `sys.exit(N)` → N, `sys.exit("msg")` → 1).
- **Stream separation**: `colab run` writes its own `[colab] ...` chatter to **stderr** and the script's output to **stdout** — so `colab run job.py > out.txt` captures only the script's stdout. (`colab exec` streams the script's stdout/stderr live to your stdout/stderr.)
- Works as a shebang: `#!/usr/bin/env -S colab run --gpu T4` makes a `chmod +x`'d `.py` a self-contained "rent a GPU, run, clean up" script. After editing CLI behavior, reinstall before testing shebangs — they resolve `colab` via `$PATH`, not the editable install.
- A nonexistent script path exits non-zero **before** allocating a VM (no wasted compute).

### Automate
- `colab secret set <KEY> --stdin` (or `colab userdata list [--json]`) — stores/lists OS-keyring secrets auto-injected into `os.environ` and `google.colab.userdata.get()` across `exec`/`run`/`repl` (agent-safe when passing `--stdin` or explicit value).
- `colab auth vm -s <name>` (alias `colab auth -s <name>`) — VM-side GCP creds (`google.colab.auth.authenticate_user()`), needed before in-VM GCS/BigQuery calls (interactive; not agent-runnable).
- `colab drivemount -s <name> [PATH] [--force-remount] [--timeout <secs>]` — mounts Drive at `/content/drive` by default, forwarding `--timeout` (`120`s default) as in-kernel `timeout_ms` and scaling the outer WebSocket timeout to `max(600, 2*timeout + 60)` (interactive; not agent-runnable).
- `colab install -s <name> pkg1 pkg2` — installs via `uv pip install --system`, falling back to `pip`. Also `colab install -s <name> -r requirements.txt`.

### Inspect & report
- `colab help` (or `colab help <cmd>`) lists/explains commands; the listing is alphabetical.
- `colab specs [--json]` lists available runtime variants, accelerators (including `G4` Blackwell), and shapes (`STANDARD`, `HIGH_RAM`).
- `colab usage [--json]` shows subscription tier, compute-unit balance, hourly burn rate, and active assignment count (via Public API `v1beta/subscription` + Tunnel API `ccu-info`).
- `colab sessions [--all-accounts]` lists server-side assignments for the active account and auto-prunes stale local entries for that account (`--all-accounts` also displays cached sessions owned by other configured accounts). Orphans with no local record show as `[?]`.
- `colab status [-s <name>] [--all-accounts]` shows hardware, IDLE/BUSY, owning account (in multi-account setups), and last execution.
- `colab log -s <name> [-n 20] [-t TYPE]` shows recent structured events; invaluable when a task fails.
- `colab log -s <name> -o summary.ipynb` exports the session as a notebook (also `.md`, `.txt`, `.jsonl` by suffix).
- `colab url -s <name>` prints a browser URL that attaches the Colab web UI to your existing CLI session instead of allocating a new VM (add `--open` to launch it).
- `colab skill` / `colab readme` print this skill and the README (handy for self-discovery); `colab completions <powershell|bash|zsh|fish|elvish>` emits shell tab-completion scripts.

## Safety
- **Always `colab stop -s <name>` (or `colab stop --all`) when done** — idle VMs burn compute units. `colab run` (without `--keep`) self-cleans even if the script errors.
- Local state lives in `~/.config/colab-cli/sessions.json` (settings in `settings.json`, history in `history/*.jsonl`). Don't edit by hand.
- **Isolate parallel/agent runs** with the global `--config <path>` flag to point session state at a scratch file (e.g. `colab --config /tmp/agent.json new -s job`).

## Recovery
- "Session not found" / 404 / 401 on exec: the backend pruned the VM. `colab exec`/`repl` detect this and clean up local state automatically — run `colab sessions` and re-create with `colab new`.
- Execution timeout or wedged kernel: `colab restart-kernel -s <name>` (keeps the VM, resets the kernel), or `colab stop` then `colab new`.

## Interactive & One-Shot LLM Chat (`colab chat`)

Use `colab chat` to talk to an OpenAI-compatible server (`/health` + `/v1/chat/completions`, e.g., `llama-server` or `vLLM`) listening on loopback inside a Colab session or locally:

- **Auto-Tunneling:** If `127.0.0.1:<port>` (default `9931`) is not already reachable locally, `colab chat` selects an active Colab session, spawns a managed OpenSSH `ProxyCommand` loopback forward (`127.0.0.1:<port>` -> `127.0.0.1:<remote-port>`), waits for `/health`, and tears the tunnel down automatically on exit.
- **Non-Interactive / Agent Use (`-p`):** Run `colab chat -s <session> -p "Analyze @src/main.rs"` for single-turn streamed output to `stdout` (diagnostics print to `stderr`).
- **Context Controls:**
  - Inline `@path/to/file` and `@path/to/dir` tokens expand UTF-8 workspace files automatically up to `--max-attach-bytes` (`65536` default), skipping build artifacts, `.git`, lockfiles, and binaries.
  - Place project rules or architecture notes in `.colab/context/` (or pass `--preset-dir <DIR>`) to pin up to `16 KiB` at token `0` for GPU KV-cache reuse across turns (`--no-preset` disables).
- **Automatic 95% Context Guard & `/ctx`:** Queries live server `max_ctx` (`/props`, `/slots`, or `/v1/models`), prints per-turn local KV cache hit & tok/s metrics on `stderr`, lets you inspect pinned vs. conversation token usage via `/ctx`, and auto-trims oldest non-system turn pairs above 95% saturation while keeping token-0 pinned context intact.
- **Failover Hot-Swap & Opt-In Checkpoints:** All state stays strictly in RAM by default. Press `Alt+S` (or `/transcript [name]`) to write a structured Markdown checkpoint to `.colab/transcripts/latest.md` and restore it anytime via `colab chat --resume` (or `/resume`). If a Colab runtime disconnects or exhausts quota mid-session, run `/endpoint <host:port>` (or launch with `--endpoint`) to pivot the live in-RAM conversation to a local OpenAI-compatible server and `/retry`.
- **Reasoning / Thinking Control:** Supports thinking models (`reasoning_content` SSE deltas) via `--think <on|hide|off>` or live `/think <on|hide|off> [--save]` (persisted in `~/.config/colab-cli/settings.json` only when `--save` is passed).
- **Inline GitHub & Web Mentions + Provenance Ledger:** Attach remote repositories, line-sliced files, issues/commits, or docs directly in RAM via `@gh:owner/repo/path#L10-L50`, `@crate:name[@ver]`, `@docs:crate[::Item]`, `@pypi:pkg[@ver]`, `@npm:pkg[@ver]`, or `@https://docs.rs/tokio`, and track SPDX licenses and salience notes across rolling context trims with `/sources` and `/note <S#> <0..3> [note]`.
- **Autonomous GitHub & Web Tools:** Pass `--web` or toggle `/web <on|off> [--save]` to expose read-only `gh_view`, `web_read`, and `web_search` tools (hardened with DNS-pinned per-hop redirect validation) to tool-capable (`--jinja`) inference endpoints.
- **Remote Scratchpad (`colab pad` & `/pad`)**: Use `colab pad <status|use|init|add|clone|run|push|pull|ls|clean>` or interactive `/pad` (`/pad auto on` for autonomous LLM builds) to compile/test Rust, Zig, C, CUDA (`NVCCFLAGS ?= -O3 -arch=native` for native `G4` Blackwell / `T4` / `L4` / `A100` / `H100`), Node/npm, and Python/uv on the Colab VM and sync clean files/binaries to `.colab/pad/`. `--win` cross-compiles Windows `.exe`/`.dll` artifacts via `zig-cc-win` matching the host architecture (`x86_64-pc-windows-gnu` or `aarch64-pc-windows-gnu`, override via `COLAB_PAD_WIN_ARCH=x64|arm64`), and `COLAB_PAD_TRANSPORT=auto|bridge|kernel|ssh` selects the execution transport.

### Local Windows Execution & Plain-Text Emoji Filter

- `/win [on|off] [--save]` (or `/pad win`, env `COLAB_WIN_EXEC=0|1`): lets the model pull cross-compiled `.exe` artifacts and execute commands natively on the local host inside `.colab/pad` via `win_exec` with bidirectional `sync_from_pad` / `sync_to_pad` sync and a 5-minute Colab runtime keepalive (`COLAB_KEEPALIVE=0` to disable; `win_exec` default: `off` until enabled via `/win on` or `COLAB_WIN_EXEC=1`).
- `/emoji [on|off] [--save]` (env `COLAB_EMOJI=0|1`): strips emojis and pictographs across live SSE `[thinking]` / `model>` streams, clipboard copies, and saved transcripts (default: `off` / filtered).
- `/hops [unlimited|<N>] [--save]` (env `COLAB_TOOL_HOPS=unlimited|<N>`): configures the per-turn autonomous tool-call round limit (default: `unlimited`; press `Ctrl+C` anytime to abort an active turn).
- **Multi-command chat batching & `/win` suite**: paste multi-line slash/prompt sequences together, chain slash commands on one line with `;` or `&&` (`/transcript t1; /clear; /resume t1`), separate arbitrary commands/prompts with `;;`, and run local `.colab/pad` tasks via `/win [status|on|off|run|pull|push|timeout]`. Cross-compiled Windows `.dll` (`cdylib` / `-shared`) and `.exe` artifacts sync automatically.
- **Developer Mode (`colab dev` & `/dev`)**: run `colab dev status --json`, `colab dev -s <session> --json exec [--win] [--pull] <cmd...>`, or `colab dev --json win [--root] [--pull] [--push] <cmd...>` for headless coding-agent workflows. Inside `colab chat` (`--dev` or `COLAB_DEV=1`), use `/dev [status|on|off]` (`--save`) for per-hop tool latency telemetry and `/dev root [on|off]` (`--save`, `COLAB_DEV_ROOT=1`) to allow `win_exec(root=true)` and `/win run --root` against the repository workspace root.
- **Self-Update & Auto-Update (`colab update` & `/update`)**: tracks GitHub Releases directly (`colab.exe` on `x86_64`, `colab-arm64.exe` on `aarch64`) with SHA-256 + PE verification and WinGet portable symlink resolution so updates apply immediately without waiting on WinGet catalog sync. Run `colab update status --json`, `colab update --check [--json]`, `colab update [--force] [--target <tag>] [--json]`, `colab update --winget`, or persist background settings in `~/.config/colab-cli/settings.json` via `colab update auto <on|off|toggle>` (`COLAB_AUTO_UPDATE=0|1`) and `colab update check <on|off|toggle>` (`COLAB_UPDATE_CHECK=0|1`). Inside `colab chat`, use `/update [help|status|check|now|auto <on|off|toggle>|winget]`. Background update hooks are automatically suppressed on `--json` commands, `completions`, `ssh --proxy-mode`, and `ssh -- <cmd>` calls to keep agent stdout/stderr streams clean.
