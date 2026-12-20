# Runtime allocation

Starting in v0.1.4, `colab new` and `colab run` can try multiple accelerators in order. The same options apply to `colab ssh` when it creates a runtime, including SSH proxy mode. An existing SSH session keeps its assigned hardware.

```powershell
colab specs
colab new --gpu 'A100,G4,L4,T4' --retries 0 -s dev
colab new --tpu 'v6e1,v5e1' --wait 120 -s tpu-dev
colab -u work run --gpu 'G4,L4,T4' train.py --epochs 5
colab attach -s browser-gpu
```

GPU choices are `T4`, `L4`, `G4` (NVIDIA Blackwell), `A100`, and `H100`. TPU choices are `v5e1` and `v6e1`, with aliases such as `v5e` and `v6e-1`. Names are case-insensitive. Choose one accelerator family per command. Omitting both flags requests CPU. Availability depends on your account tier and Colab capacity.

## Inspecting catalog specs, usage & attaching to live VMs

- **Runtime catalog (`colab specs [--json]`):** Queries `GET /v1beta/runtimespecs` on `colaboratory.googleapis.com` when the Public API or a GCP `quota_project` is configured (see `colab init-gcp-project-for-public-api`), falling back cleanly to the built-in accelerator and shape catalog (`DEFAULT` CPU, `GPU`: `T4`, `L4`, `G4`, `A100`, `H100`, and `TPU`: `V5E1`, `V6E1` across `STANDARD` and `HIGH_RAM` shapes).
- **Compute units & tier telemetry (`colab usage [--json]`):** Combines subscription tier metadata (`v1beta/subscription` when Public API access is enabled) with live compute-unit balance, hourly consumption rate, and active assignment counts (`tun/m/ccu-info`).
- **Adopting an already-running VM (`colab attach`):** Instead of allocating a second billable runtime when a notebook is already open in your browser, run `colab attach [<endpoint-or-prefix>] [-s NAME] [--json]`. When exactly one untracked remote VM is active on the selected account, `attach` selects it automatically, queries `GET /api/kernels` to bind its live `python3` kernel, and saves the DPAPI-sealed session locally.
- **Multi-account pools (`-u/--user`):** Pass `-u <alias>` (or `COLAB_USER`) to allocate or attach against a specific Google account profile without switching global defaults. `colab sessions` reconciles only the active account's sessions; pass `--all-accounts` to inspect tracked runtimes across all configured accounts.

## Retries and wait limits

- `--retries 1` is the default: the initial attempt plus one retry per accelerator for transient failures. Use `--retries 0` to move on after one attempt, or set `COLAB_CLI_ASSIGN_RETRIES` to change the default.
- `--wait SECONDS` sets a total allocation budget after authentication. With a list of accelerators, the CLI tries each eligible target once per round. With one target, it applies `--retries` within each round. It keeps polling transient failures until the budget expires and does not revisit rejected targets. `--wait 0` disables polling.
- Each attempt is capped at 45 seconds for CPU and GPU, or 120 seconds for TPU, including the assignment lookup and any reconciliation. A shorter remaining `--wait` budget takes precedence. Progress and the remaining wait budget are printed to stderr. `--timeout` on `run` controls kernel execution separately.
- `--high-mem` requests High-RAM on CPU, T4, and A100. The CLI keeps the supported shape on L4, G4, H100, and both TPU types.

## Reading allocation failures

HTTP 429 and 502 through 504, along with interrupted or timed-out connections, are treated as transient. HTTP 400, 403, and 412 move to the next target without retrying the rejected one. These status codes alone do not establish why Google declined a request.

If an assignment request may have created a VM, the CLI checks the same allocation before moving on. If the outcome cannot be confirmed, it stops. Run `colab sessions` (or `colab sessions --all-accounts` in multi-account setups) before trying again, then stop any unwanted runtime with `colab stop -s NAME` (or `colab stop --all`). See [Architecture & security](architecture.md) for DPAPI session-token sealing, multi-account credential isolation, single-WebSocket session rotation, and runtime recovery details.

## Live verification

The `H100,A100,L4` chain reached L4 in order after H100 returned HTTP 400 and A100 returned HTTP 503. L4 allocated in its standard shape even with `--high-mem`. The `v6e1,v5e1` chain tried both targets and reported timeouts. Successful TPU allocation was not verified. The server listed no active runtimes after cleanup.
