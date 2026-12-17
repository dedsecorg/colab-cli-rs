# Runtime allocation

Starting in v0.1.4, `colab new` and `colab run` can try multiple accelerators in order. The same options apply to `colab ssh` when it creates a runtime, including SSH proxy mode. An existing SSH session keeps its assigned hardware.

```powershell
colab new --gpu 'A100,L4,T4' --retries 0 -s dev
colab new --tpu 'v6e1,v5e1' --wait 120 -s tpu-dev
colab run --gpu 'L4,T4' train.py --epochs 5
```

GPU choices are `T4`, `L4`, `G4`, `A100`, and `H100`. TPU choices are `v5e1` and `v6e1`, with aliases such as `v5e` and `v6e-1`. Names are case-insensitive. Choose one accelerator family per command. Omitting both flags requests CPU. Availability depends on your account and Colab capacity.

## Retries and wait limits

- `--retries 1` is the default: the initial attempt plus one retry per accelerator for transient failures. Use `--retries 0` to move on after one attempt, or set `COLAB_CLI_ASSIGN_RETRIES` to change the default.
- `--wait SECONDS` sets a total allocation budget after authentication. With a list of accelerators, the CLI tries each eligible target once per round. With one target, it applies `--retries` within each round. It keeps polling transient failures until the budget expires and does not revisit rejected targets. `--wait 0` disables polling.
- Each attempt is capped at 45 seconds for CPU and GPU, or 120 seconds for TPU, including the assignment lookup and any reconciliation. A shorter remaining `--wait` budget takes precedence. Progress and the remaining wait budget are printed to stderr. `--timeout` on `run` controls kernel execution separately.
- `--high-mem` requests High-RAM on CPU, T4, and A100. The CLI keeps the supported shape on L4, G4, H100, and both TPU types.

## Reading allocation failures

HTTP 429 and 502 through 504, along with interrupted or timed-out connections, are treated as transient. HTTP 400, 403, and 412 move to the next target without retrying the rejected one. These status codes alone do not establish why Google declined a request.

If an assignment request may have created a VM, the CLI checks the same allocation before moving on. If the outcome cannot be confirmed, it stops. Run `colab sessions` before trying again, then stop any unwanted runtime with `colab stop -s NAME` (or `colab stop --all`). See [Architecture & security](architecture.md) for single-WebSocket session rotation and runtime recovery details.

## Live verification

The `H100,A100,L4` chain reached L4 in order after H100 returned HTTP 400 and A100 returned HTTP 503. L4 allocated in its standard shape even with `--high-mem`. The `v6e1,v5e1` chain tried both targets and reported timeouts. Successful TPU allocation was not verified. The server listed no active runtimes after cleanup.
