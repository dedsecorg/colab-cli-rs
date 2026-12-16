param(
    [Parameter(Mandatory = $true)]
    [string]$Version,

    [string]$ZipPath = "",

    [string]$InstallerSha256 = "",

    [string]$Arm64ZipPath = "",

    [string]$Arm64InstallerSha256 = "",

    [string]$ReleaseDate = "",

    [string]$InstallerUrl = "",

    [string]$Arm64InstallerUrl = "",

    [string]$OutDir = ""
)

$ErrorActionPreference = 'Stop'
$cleanVer = $Version.TrimStart('v')
if (-not $OutDir) {
    $OutDir = Join-Path $PSScriptRoot 'winget'
}
New-Item -ItemType Directory -Force $OutDir | Out-Null

if ($ZipPath -and (Test-Path $ZipPath)) {
    $InstallerSha256 = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToUpperInvariant()
} elseif ($InstallerSha256) {
    $InstallerSha256 = $InstallerSha256.Trim().ToUpperInvariant()
} else {
    throw "Specify either an existing -ZipPath or -InstallerSha256."
}

if ($InstallerSha256 -notmatch '^[0-9A-F]{64}$') {
    throw "Invalid x64 SHA-256 hash: $InstallerSha256"
}

if ($Arm64ZipPath) {
    if (-not (Test-Path $Arm64ZipPath)) {
        throw "Specified -Arm64ZipPath does not exist: $Arm64ZipPath"
    }
    $Arm64InstallerSha256 = (Get-FileHash -Path $Arm64ZipPath -Algorithm SHA256).Hash.ToUpperInvariant()
} elseif ($Arm64InstallerSha256) {
    $Arm64InstallerSha256 = $Arm64InstallerSha256.Trim().ToUpperInvariant()
}

if ($Arm64InstallerSha256 -and ($Arm64InstallerSha256 -notmatch '^[0-9A-F]{64}$')) {
    throw "Invalid arm64 SHA-256 hash: $Arm64InstallerSha256"
}

if (-not $ReleaseDate) {
    $ReleaseDate = (Get-Date).ToString('yyyy-MM-dd')
}

$ghHost = 'https://' + 'github.com'
$akaHost = 'https://' + 'aka.ms'
$pubUrl = "$ghHost/dedsecorg"
$repoUrl = "$pubUrl/colab-cli-rs"
$supportUrl = "$repoUrl/issues"
$licenseUrl = "$repoUrl/blob/main/LICENSE"
$notesUrl = "$repoUrl/releases/tag/v$cleanVer"
$zipUrl = if ($InstallerUrl) { $InstallerUrl } else { "$repoUrl/releases/download/v$cleanVer/colab-windows-x86_64-v$cleanVer.zip" }
$arm64ZipUrl = if ($Arm64InstallerUrl) { $Arm64InstallerUrl } else { "$repoUrl/releases/download/v$cleanVer/colab-windows-arm64-v$cleanVer.zip" }

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

$verYaml = @(
    "# yaml-language-server: `$schema=$akaHost/winget-manifest.version.1.10.0.schema.json",
    "",
    "PackageIdentifier: dedsecorg.ColabCli",
    "PackageVersion: $cleanVer",
    "DefaultLocale: en-US",
    "ManifestType: version",
    "ManifestVersion: 1.10.0",
    ""
) -join "`n"

$localeYaml = @(
    "# yaml-language-server: `$schema=$akaHost/winget-manifest.defaultLocale.1.10.0.schema.json",
    "",
    "PackageIdentifier: dedsecorg.ColabCli",
    "PackageVersion: $cleanVer",
    "PackageLocale: en-US",
    "Publisher: dedsecorg",
    "PublisherUrl: $pubUrl",
    "PublisherSupportUrl: $supportUrl",
    "Author: dedsecorg",
    "PackageName: Colab CLI",
    "PackageUrl: $repoUrl",
    "License: Apache-2.0",
    "LicenseUrl: $licenseUrl",
    "ShortDescription: Native Windows Google Colab CLI for GPU runtimes, SSH tunnels, scratchpad builds, and in-RAM LLM chat.",
    "Moniker: colab",
    "Tags:",
    "  - cli",
    "  - colab",
    "  - cuda",
    "  - google-colab",
    "  - gpu",
    "  - llm",
    "  - python",
    "  - ssh",
    "ReleaseNotesUrl: $notesUrl",
    "ManifestType: defaultLocale",
    "ManifestVersion: 1.10.0",
    ""
) -join "`n"

$instLines = [System.Collections.Generic.List[string]]@(
    "# yaml-language-server: `$schema=$akaHost/winget-manifest.installer.1.10.0.schema.json",
    "",
    "PackageIdentifier: dedsecorg.ColabCli",
    "PackageVersion: $cleanVer",
    "InstallerLocale: en-US",
    "InstallerType: zip",
    "NestedInstallerType: portable",
    "NestedInstallerFiles:",
    "  - RelativeFilePath: colab.exe",
    "    PortableCommandAlias: colab",
    "UpgradeBehavior: install",
    "Commands:",
    "  - colab",
    "ReleaseDate: $ReleaseDate",
    "Installers:",
    "  - Architecture: x64",
    "    InstallerUrl: $zipUrl",
    "    InstallerSha256: $InstallerSha256"
)

if ($Arm64InstallerSha256) {
    $instLines.Add("  - Architecture: arm64")
    $instLines.Add("    InstallerUrl: $arm64ZipUrl")
    $instLines.Add("    InstallerSha256: $Arm64InstallerSha256")
}

$instLines.Add("ManifestType: installer")
$instLines.Add("ManifestVersion: 1.10.0")
$instLines.Add("")
$instYaml = $instLines -join "`n"

[System.IO.File]::WriteAllText((Join-Path $OutDir 'dedsecorg.ColabCli.yaml'), $verYaml, $utf8NoBom)
[System.IO.File]::WriteAllText((Join-Path $OutDir 'dedsecorg.ColabCli.locale.en-US.yaml'), $localeYaml, $utf8NoBom)
[System.IO.File]::WriteAllText((Join-Path $OutDir 'dedsecorg.ColabCli.installer.yaml'), $instYaml, $utf8NoBom)

$archSummary = if ($Arm64InstallerSha256) { "x64=$InstallerSha256, arm64=$Arm64InstallerSha256" } else { "x64=$InstallerSha256" }
Write-Host "[winget] Wrote dedsecorg.ColabCli v$cleanVer manifests to '$OutDir' ($archSummary)."
