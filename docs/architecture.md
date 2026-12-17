# Architecture & Security Overview

`colab-cli-rs` is a standalone, single-binary native Windows (`x86_64` and `aarch64`) Rust client for Google Colab runtimes, OpenSSH `ProxyCommand` tunnels, remote Linux/CUDA scratchpad builds, and in-RAM OpenAI-compatible LLM chat.

## Module layout

| Module | Responsibility |
| :--- | :--- |
| `src/main.rs` | Clap CLI surface, subcommand dispatch, `BUNDLED_README` / `BUNDLED_SKILL` embedding, and stream-safe background update hook gating |
| `src/auth.rs` | OAuth2 PKCE loopback & headless flows, ADC loading, bounded Windows Credential Manager chunking, and cross-process refresh locking |
| `src/client.rs` | Colab Tunnel API (`colab.research.google.com`) & Public API (`colaboratory.googleapis.com`) runtime assignment, ordered hardware fallback, and chunked `4 MiB` Contents API uploads (up to `512 MiB`) |
| `src/runtime.rs` | Single-WebSocket Jupyter v5.1+ `/api/kernels/{id}/channels` execution engine, UUIDv4 `session_id` rotation, CPython `SystemExit` translation, and bounded stream output capture |
| `src/ssh.rs` | WebSocket-to-stdio OpenSSH `ProxyCommand` tunnel, transparent proxy token rotation on HTTP `401`/`403`, HTTP error diagnostics, and child process-tree cleanup |
| `src/pad.rs` | Remote `/content/scratch/work` toolchain bootstrap (`Rust`, `Zig`, `C/CUDA`, `Node/npm`, `Python/uv`), adaptive `bridge`/`kernel`/`ssh` transport, `zig-cc-win` dual-architecture Windows cross-compilation, and `.colab/pad` artifact sync |
| `src/chat.rs` | Zero-disk-by-default streaming SSE chat REPL & one-shot runner, token-0 KV-prefix pinning, `@` local/remote mentions, `95%` context window guard, and multi-hop tool dispatch |
| `src/browse.rs` | Read-only `gh_view`, `web_read`, and `web_search` fetchers hardened with DNS-pinned per-hop redirect validation and private/loopback/metadata IP blocklists |
| `src/state.rs` | Cross-process file-locked (`fs2`) atomic state persistence for `sessions.json`, `settings.json`, and `history/*.jsonl` with Windows sharing-violation retries and reserved device-name validation |
| `src/update.rs` | Direct GitHub Releases updater (`x86_64` & `aarch64`) with trusted-host validation, `MZ` PE + `.sha256` verification, WinGet symlink resolution, atomic `.old` rollback swap, and 30-minute failure backoff |

## Runtime execution & WebSocket session rotation

Jupyter's Tornado server tracks active channel connections by `session_id`. Reconnecting quickly with a static session identifier triggers server-side `Replacing stale connection` delays across rapid CLI invocations.

`src/runtime.rs` coalesces silent kernel liveness probing and user payload execution onto a **single `TCP_NODELAY` WebSocket stream**, rotating a fresh UUIDv4 `session_id` on every connection attempt (synchronized across `?session_id=` and `header.session`) with `[6s, 9s, 10s]` handshake retry budgets. If an idle runtime accepts the HTTP `101` upgrade and closes with zero frames or a reaped kernel ID, the client automatically re-provisions the kernel and retries transparently.

## Scratchpad transport & dual-architecture cross-compile

`colab pad` and `colab dev exec` execute inside `/content/scratch/work` using one of three transports (`COLAB_PAD_TRANSPORT=auto|bridge|kernel|ssh`):

1. **Loopback SSH mux bridge (`bridge`):** Reuses a backgrounded local port-forward (`pad-bridge-<session>.json`, guarded by per-session lockfiles) for low-latency repeated commands.
2. **Direct Jupyter kernel transport (`kernel`):** Seeds the embedded controller (`pad-ctl.sh`) over the persistent kernel channel with a TTL-cached verification digest—eliminating any dependency on a local OpenSSH client or free remote SSH connection slots.
3. **One-shot OpenSSH (`ssh`):** Runs commands over an ephemeral `colab ssh` invocation with process-group timeout supervision.

When `--win` is passed, `pad-ctl.sh` configures `zig-cc-win` and `zig-cxx-win` wrappers targeting `x86_64-pc-windows-gnu` on `x64` hosts or `aarch64-pc-windows-gnu` on `ARM64` hosts (overridable via `COLAB_PAD_WIN_ARCH=x64|arm64`). With `--pull`, clean source files and compiled `.exe` / `.dll` artifacts are synced back to `.colab/pad/`.

## Security & update invariants

- **Direct GitHub Releases self-updates (zero WinGet queue lag):** Both manual `colab update` and persistent `colab update auto on` fetch release metadata from `api.github.com` (with strict HTTPS host allowlisting), validate the Windows `MZ` PE header, exact asset byte length, and 64-character `.sha256` checksum before renaming, and resolve `%LOCALAPPDATA%\Microsoft\WinGet\Links\colab.exe` symlinks to the underlying portable binary. Users who bootstrap via `winget install dedsecorg.ColabCli` still receive verified updates straight from GitHub Releases as soon as a tag is published.
- **SSRF-hardened autonomous web fetching:** `src/browse.rs` resolves DNS at each redirect hop, blocks loopback, RFC1918, link-local (`169.254.169.254` cloud metadata), CGNAT, and IPv6 local ranges, and pins the validated socket IP on the outbound `reqwest` client so DNS rebinding or open redirects cannot pivot into internal endpoints.
- **Bounded credential storage & locked refresh:** OAuth2 tokens stored in Windows Credential Manager are split into bounded `2560`-byte UTF-8 chunks (remaining backward-compatible with legacy UTF-16LE entries) while `oauth-refresh.lock` serializes token refreshes across concurrent CLI processes.
- **Opt-in local host execution:** `win_exec` inside `colab chat` is disabled by default (`COLAB_WIN_EXEC=0`) and jailed to `.colab/pad` unless the user explicitly enables `/win on` (and `/dev root on` for workspace-root access), with output capture capped at `256 KiB` per stream.
