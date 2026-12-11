# Colab CLI for Windows

Run Python on Google Colab, move files, and connect over SSH from PowerShell. The Windows x64 release is a single `colab.exe` that runs without WSL or a local Python environment.

[![Latest release](https://img.shields.io/github/v/release/dedsecorg/colab-cli-rs?label=release)](https://github.com/dedsecorg/colab-cli-rs/releases/latest)
[![Apache 2.0 license](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Sponsors](https://img.shields.io/github/sponsors/dedsecorg?style=flat&logo=githubsponsors&color=ea4aaa)](https://github.com/sponsors/dedsecorg)

**[Download `colab.exe` for Windows x64](https://github.com/dedsecorg/colab-cli-rs/releases/latest/download/colab.exe)** · [ZIP and SHA-256 checksum](https://github.com/dedsecorg/colab-cli-rs/releases/latest)

## Get started

Put `colab.exe` in a folder on your `PATH`, such as `$env:USERPROFILE\.local\bin`. If you’re running it directly from the download folder, use `.\colab.exe` in place of `colab`.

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

The release workflow targets Windows x64.

## License

An unofficial Rust port of [Google Colab CLI](https://github.com/googlecolab/google-colab-cli). Licensed under [Apache 2.0](LICENSE). See [NOTICE](NOTICE) for attribution.
