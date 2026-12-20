# Architecture & Security Overview

`colab-cli-rs` is a standalone, single-binary native Windows (`x86_64` and `aarch64`) Rust client for Google Colab runtimes, OpenSSH `ProxyCommand` tunnels, remote Linux/CUDA scratchpad builds, and in-RAM OpenAI-compatible LLM chat.

## Module layout

| Module | Responsibility |
| :--- | :--- |
| `src/main.rs` | Clap CLI surface, subcommand dispatch (`auth`, `attach`, `specs`, `usage`, `init-gcp-project-for-public-api`), `BUNDLED_README` / `BUNDLED_SKILL` embedding, silent `os.environ` + `google.colab.userdata` setup-frame synthesis, and stream-safe background update hook gating |
| `src/auth.rs` | Multi-account OAuth2 PKCE loopback & headless flows, tiered account resolution (`-u/--user` > `preferred_user` > `last_user` > single account > `default`), ADC loading, isolated Windows Credential Manager slots (`oauth_token:<alias>`, `secret:<alias>:<KEY>`, `secret:*:<KEY>`), bounded `2560`-byte chunking, and cross-process refresh locking |
| `src/client.rs` | Colab Tunnel API (`colab.research.google.com`) & Public API (`colaboratory.googleapis.com`) runtime assignment, `v1beta/runtimespecs` + built-in catalog (`G4` Blackwell, `T4`, `L4`, `A100`, `H100`, `V5E1`, `V6E1`), `v1beta/subscription` + `ccu-info` usage reporting, ordered hardware fallback, HTTP/HTTPS/`SOCKS5`/`SOCKS5h` proxy support (`--proxy` / `COLAB_PROXY`), and chunked `4 MiB` Contents API uploads (up to `512 MiB`) |
| `src/runtime.rs` | Single-WebSocket Jupyter v5.1+ `/api/kernels/{id}/channels` execution engine, `GET /api/kernels` live kernel discovery (`colab attach`), UUIDv4 `session_id` rotation, silent non-history setup-frame injection, CPython `SystemExit` translation, and bounded stream output capture |
| `src/ssh.rs` | WebSocket-to-stdio OpenSSH `ProxyCommand` tunnel, automatic `--user <alias>` forwarding for multi-account sessions, transparent proxy token rotation on HTTP `401`/`403`, HTTP error diagnostics, and child process-tree cleanup |
| `src/pad.rs` | Remote `/content/scratch/work` toolchain bootstrap (`Rust`, `Zig`, `C/CUDA` with `-arch=native` for `G4` Blackwell / CUDA 13.0+ through `T4`/`H100`, `Node/npm`, `Python/uv`), adaptive `bridge`/`kernel`/`ssh` transport, `zig-cc-win` dual-architecture Windows cross-compilation, and `.colab/pad` artifact sync |
| `src/chat.rs` | Zero-disk-by-default streaming SSE chat REPL & one-shot runner, token-0 KV-prefix pinning, `@` local/remote mentions, `95%` context window guard, and multi-hop tool dispatch |
| `src/browse.rs` | Read-only `gh_view`, `web_read`, and `web_search` fetchers hardened with DNS-pinned per-hop redirect validation and private/loopback/metadata IP blocklists |
| `src/state.rs` | Cross-process file-locked (`fs2`) atomic state persistence for account-owned `sessions.json` (with Windows DPAPI `CryptProtectData` `dpapi:v1:` proxy-token sealing), `settings.json` (per-account metadata & secret key index), and `history/*.jsonl` with Windows sharing-violation retries and reserved device-name validation |
| `src/update.rs` | Direct GitHub Releases updater (`x86_64` & `aarch64`) with trusted-host validation, `MZ` PE + `.sha256` verification, WinGet symlink resolution, atomic `.old` rollback swap, and 30-minute failure backoff |

## Multi-account isolation & live kernel attachment

`src/auth.rs` and `src/state.rs` isolate credentials, quota projects, secrets, and tracked sessions per Google account while keeping single-account installs zero-config:

- **Deterministic account resolution:** Active identity resolves in strict precedence order: `-u/--user` (`COLAB_USER` or `COLAB_ACCOUNT`) > `settings.preferred_user` (`colab auth prefer`) > `settings.last_user` (`colab auth switch`) > sole configured account > legacy `default` (`oauth_token`).
- **Account-scoped session reconciliation:** Every `SessionState` entry records its owning `account` alias. `colab sessions` only reconciles and prunes stale entries belonging to the active account (`--all-accounts` surfaces cached sessions across other profiles without cross-account pruning), and `src/ssh.rs` forwards `--user <alias>` into generated OpenSSH `ProxyCommand` lines so background tunnel refreshes authenticate against the owning profile.
- **Live browser runtime binding (`colab attach`):** Inspects remote assignments on the active account, selects an untracked runtime (automatically when one untracked VM is running, or by endpoint ID/prefix), and queries `GET /api/kernels` to bind the active `python3` kernel (ranked by live WebSocket `connections` and `last_activity`) so CLI `exec`/`repl` share in-memory kernel state with an open browser session.

## Runtime execution & WebSocket session rotation

Jupyter's Tornado server tracks active channel connections by `session_id`. Reconnecting quickly with a static session identifier triggers server-side `Replacing stale connection` delays across rapid CLI invocations.

`src/runtime.rs` coalesces silent kernel liveness probing and user payload execution onto a **single `TCP_NODELAY` WebSocket stream**, rotating a fresh UUIDv4 `session_id` on every connection attempt (synchronized across `?session_id=` and `header.session`) with `[6s, 9s, 10s]` handshake retry budgets. If an idle runtime accepts the HTTP `101` upgrade and closes with zero frames or a reaped kernel ID, the client automatically re-provisions the kernel and retries transparently.

## Scratchpad transport & dual-architecture cross-compile

`colab pad` and `colab dev exec` execute inside `/content/scratch/work` using one of three transports (`COLAB_PAD_TRANSPORT=auto|bridge|kernel|ssh`):

1. **Loopback SSH mux bridge (`bridge`):** Reuses a backgrounded local port-forward (`pad-bridge-<session>.json`, guarded by per-session lockfiles) for low-latency repeated commands.
2. **Direct Jupyter kernel transport (`kernel`):** Seeds the embedded controller (`pad-ctl.sh`) over the persistent kernel channel with a TTL-cached verification digest—eliminating any dependency on a local OpenSSH client or free remote SSH connection slots.
3. **One-shot OpenSSH (`ssh`):** Runs commands over an ephemeral `colab ssh` invocation with process-group timeout supervision.

When `--win` is passed, `pad-ctl.sh` configures `zig-cc-win` and `zig-cxx-win` wrappers targeting `x86_64-pc-windows-gnu` on `x64` hosts or `aarch64-pc-windows-gnu` on `ARM64` hosts (overridable via `COLAB_PAD_WIN_ARCH=x64|arm64`). CUDA projects scaffolded via `colab pad init cuda` default to `NVCCFLAGS ?= -O3 -arch=native` so kernels compile natively on `G4` Blackwell (`sm_120` / CUDA 13.0) as well as `T4`, `L4`, `A100`, and `H100` runtimes. With `--pull`, clean source files and compiled `.exe` / `.dll` artifacts are synced back to `.colab/pad/`.

## Security & update invariants

- **Direct GitHub Releases self-updates (zero WinGet queue lag):** Both manual `colab update` and persistent `colab update auto on` fetch release metadata from `api.github.com` (with strict HTTPS host allowlisting), validate the Windows `MZ` PE header, exact asset byte length, and 64-character `.sha256` checksum before renaming, and resolve `%LOCALAPPDATA%\Microsoft\WinGet\Links\colab.exe` symlinks to the underlying portable binary. Users who bootstrap via `winget install dedsecorg.ColabCli` still receive verified updates straight from GitHub Releases as soon as a tag is published.
- **Windows DPAPI session-token sealing at rest:** `src/state.rs` seals `SessionState.token` (the Colab runtime proxy token) on serialization using Windows DPAPI (`CryptProtectData` / `CryptUnprotectData` with `CRYPTPROTECT_UI_FORBIDDEN` and domain-separated entropy `colab-cli:session-proxy-token:v1`), persisting `dpapi:v1:<base64url>` ciphertexts in `sessions.json` while seamlessly migrating legacy plaintext entries on load.
- **Per-account Windows Credential Manager slots & locked refresh:** OAuth2 credentials are isolated per profile (`oauth_token` for `default`, `oauth_token:<alias>` for named accounts) and encoded into bounded `2560`-byte UTF-8 payloads (backward-compatible with legacy UTF-16LE blobs) while `oauth-refresh.lock` serializes refreshes across concurrent CLI processes.
- **Zero-leak in-RAM `userdata` & `os.environ` secret injection:** `colab auth secret` stores secret values exclusively in Windows Credential Manager (`secret:<alias>:<KEY>` or `secret:*:<KEY>` for `--global`), recording only key names in `settings.json`. During `exec`, `run`, and `repl`, effective secrets (`--env KEY=VALUE` > account scope > global scope) are injected over a silent non-history (`store_history=false`) WebSocket setup frame into `os.environ` and a closure-backed `google.colab.userdata.get()` module—never writing secret values to `history/*.jsonl` or `<notebook>_output.ipynb`.
- **SSRF-hardened autonomous web fetching & explicit proxy routing:** `src/browse.rs` resolves DNS at each redirect hop, blocks loopback, RFC1918, link-local (`169.254.169.254` cloud metadata), CGNAT, and IPv6 local ranges, and pins the validated socket IP on the outbound `reqwest` client so DNS rebinding or open redirects cannot pivot into internal endpoints. Authenticated CLI and updater clients honor explicit `--proxy` / `COLAB_PROXY` routing across `http://`, `https://`, `socks5://`, and `socks5h://`.
- **Opt-in local host execution:** `win_exec` inside `colab chat` is disabled by default (`COLAB_WIN_EXEC=0`) and jailed to `.colab/pad` unless the user explicitly enables `/win on` (and `/dev root on` for workspace-root access), with output capture capped at `256 KiB` per stream.
