# colab-cli-rs (`colab.exe`)

[![GitHub Sponsors](https://img.shields.io/github/sponsors/dedsecorg?style=flat&logo=githubsponsors&color=ea4aaa)](https://github.com/sponsors/dedsecorg)

Unofficial Windows-first Rust port of [Google Colab CLI](https://github.com/googlecolab/google-colab-cli). Not affiliated with or endorsed by Google LLC.

Run Python in Colab, manage runtimes and files, and connect over SSH from Windows without a local Python environment or WSL. The CLI embeds this README and the upstream agent guide as `colab readme` and `colab skill` (also `colab README` and `colab SKILL`). The release workflow builds Windows x64; other platforms are not verified.

![FP16 matrix multiplication throughput measured on a Colab Tesla T4](docs/t4_benchmark.png)

## Installation

Download `colab.exe` or the Windows x64 ZIP from [GitHub Releases](https://github.com/dedsecorg/colab-cli-rs/releases) once a release is published. Put the executable in a directory on your `PATH`, such as `$env:USERPROFILE\.local\bin`. OpenSSH commands require a local `ssh.exe`.

To build from source using the Rust toolchain:

```powershell
git clone https://github.com/dedsecorg/colab-cli-rs.git
cd colab-cli-rs
cargo build --release --locked
.\target\release\colab.exe version
```

## Quick start

```powershell
colab whoami
colab usage
colab new --gpu T4 -s dev
"import torch; print(torch.cuda.get_device_name(0))" | colab exec -s dev
colab ssh -s dev -- nvidia-smi
colab ssh -s dev
colab stop -s dev
```

GPU availability and quota depend on your Colab account. `colab run --gpu T4 train.py --epochs 5` runs a script on a fresh runtime and releases it on exit unless you pass `--keep`. `colab stop --all` stops tracked sessions; run `colab sessions` to check server-side assignments.

## Cursor / VS Code Remote-SSH

Use an Ed25519 or ECDSA key and add a host entry to `$env:USERPROFILE\.ssh\config`. Adjust the executable path to match your installation.

```sshconfig
Host colab-t4
    User root
    HostName colab-runtime
    ProxyCommand C:/Users/<YOU>/.local/bin/colab.exe ssh --proxy-mode -s cursor-gpu --gpu T4
```

Connect to `colab-t4` with Remote-SSH and open `/content`. The proxy requests a T4 runtime if that session does not exist. OpenSSH applies its normal host-key checks; a replacement runtime may present a new host key. Add `--rm` to the proxy command to request teardown on disconnect.

## AI coding agents

Run `colab skill` to print the original upstream operator guide. It includes installation instructions for Google's Python CLI; skip those when using this Rust executable. To save it as a project agent skill, run:

```powershell
$skillDir = '.cursor/skills/colab-operator'
New-Item -ItemType Directory -Force $skillDir | Out-Null
colab skill | Set-Content -Encoding utf8 (Join-Path $skillDir 'SKILL.md')
```

## Authentication

- **OAuth 2.0 (default):** Opens a browser with local callback and PKCE and saves the token in Windows Credential Manager. Set `$env:COLAB_NO_BROWSER = '1'` for the bundled client's remote copy-paste flow. For custom desktop OAuth credentials, pass `-c path\to\client_secret.json` and use the local callback.
- **Application Default Credentials:** Pass `--auth=adc` on each command to use an authorized-user credential from `GOOGLE_APPLICATION_CREDENTIALS` or the default `%APPDATA%\gcloud\application_default_credentials.json`.

## License

[Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE) for attribution.
