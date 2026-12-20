<#
.SYNOPSIS
Configure host-level Rust build acceleration for KumoSQL-Rust on Windows.

.DESCRIPTION
Installs sccache and cargo-nextest into %USERPROFILE%\.cargo\bin (unless already
present), writes user-level %USERPROFILE%\.cargo\config.toml with sccache and LLD,
and sets persistent User environment variables (RUSTC_WRAPPER, SCCACHE_DIR,
SCCACHE_CACHE_SIZE, PYO3_PYTHON). Never modifies repository files.

.PARAMETER CacheSize
Maximum local sccache disk cache size (default: 25G).

.PARAMETER DryRun
Print planned actions without installing binaries or modifying config/env.
#>
[CmdletBinding()]
param(
    [string]$CacheSize = "25G",
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"

$cargoBin = Join-Path $HOME ".cargo\bin"
$cargoConfigPath = Join-Path $HOME ".cargo\config.toml"
$cacheDir = Join-Path $HOME ".cache\sccache"

function Resolve-PythonExe {
    if ($env:PYO3_PYTHON -and (Test-Path $env:PYO3_PYTHON)) {
        return $env:PYO3_PYTHON
    }
    $uvRoot = Join-Path $env:APPDATA "uv\python"
    if (Test-Path $uvRoot) {
        $candidate = Get-ChildItem -Path $uvRoot -Filter "python.exe" -Recurse -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($candidate) { return $candidate.FullName }
    }
    $cmd = Get-Command python -ErrorAction SilentlyContinue
    if ($cmd -and $cmd.Source -notlike "*WindowsApps*") {
        return $cmd.Source
    }
    return $null
}

function Resolve-GnuLld {
    $toolchains = Join-Path $HOME ".rustup\toolchains"
    if (Test-Path $toolchains) {
        $candidate = Get-ChildItem -Path $toolchains -Filter "ld.lld.exe" -Recurse -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -like "*stable-x86_64-pc-windows-gnu*" } |
            Select-Object -First 1
        if ($candidate) { return $candidate.FullName }
    }
    return $null
}

function Install-GitHubZipTool {
    param(
        [string]$ExeName,
        [string]$Repo,
        [string]$AssetPattern
    )
    if (Get-Command $ExeName -ErrorAction SilentlyContinue) {
        Write-Host "[ok] $ExeName already installed"
        return
    }
    if ($DryRun) {
        Write-Host "[dry-run] would install $ExeName from GitHub repo $Repo ($AssetPattern)"
        return
    }
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
        throw "GitHub CLI (gh) not found. Install $ExeName manually (e.g. 'cargo install --locked $ExeName') and re-run."
    }
    $tmp = Join-Path $env:TEMP ("kumosql-setup-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmp | Out-Null
    try {
        gh release download --repo $Repo -p $AssetPattern -D $tmp --clobber
        $zip = Get-ChildItem $tmp -Filter "*.zip" | Select-Object -First 1
        if (-not $zip) { throw "No zip asset matched $AssetPattern in $Repo" }
        Expand-Archive -Path $zip.FullName -DestinationPath "$tmp\out" -Force
        $exe = Get-ChildItem "$tmp\out" -Recurse -Filter $ExeName | Select-Object -First 1
        if (-not $exe) { throw "Could not locate $ExeName inside $($zip.Name)" }
        New-Item -ItemType Directory -Force -Path $cargoBin | Out-Null
        Copy-Item $exe.FullName (Join-Path $cargoBin $ExeName) -Force
        Write-Host "[installed] $ExeName -> $cargoBin"
    }
    finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }
}

Install-GitHubZipTool -ExeName "sccache.exe" -Repo "mozilla/sccache" -AssetPattern "sccache-*-x86_64-pc-windows-msvc.zip"
Install-GitHubZipTool -ExeName "cargo-nextest.exe" -Repo "nextest-rs/nextest" -AssetPattern "cargo-nextest-*-x86_64-pc-windows-msvc.zip"

$pythonExe = Resolve-PythonExe
$gnuLld = Resolve-GnuLld

$cacheDirToml = ($cacheDir -replace '\\', '/')
$lines = @(
    "# Host-level build acceleration (user-global; do not commit to repo .cargo/config.toml)."
    "[build]"
    'rustc-wrapper = "sccache"'
    "# sccache skips crates compiled with incremental compilation enabled."
    "incremental = false"
    ""
    "[env]"
    "SCCACHE_DIR = { value = `"$cacheDirToml`", force = false }"
    "SCCACHE_CACHE_SIZE = { value = `"$CacheSize`", force = false }"
)
if ($pythonExe) {
    $pyToml = ($pythonExe -replace '\\', '/')
    $lines += "PYO3_PYTHON = { value = `"$pyToml`", force = false }"
}
if ($gnuLld) {
    $lldToml = ($gnuLld -replace '\\', '/')
    $lines += @(
        ""
        "[target.x86_64-pc-windows-gnu]"
        "linker = `"$lldToml`""
        'rustflags = ["-C", "linker-flavor=ld"]'
    )
}
$lines += @(
    ""
    "[target.x86_64-pc-windows-msvc]"
    'linker = "lld-link.exe"'
)
$configBody = ($lines -join "`n") + "`n"

if ($DryRun) {
    Write-Host "[dry-run] would write ${cargoConfigPath}:"
    Write-Host $configBody
    exit 0
}

New-Item -ItemType Directory -Force -Path $cacheDir | Out-Null
New-Item -ItemType Directory -Force -Path (Split-Path $cargoConfigPath) | Out-Null
if (Test-Path $cargoConfigPath) {
    Copy-Item $cargoConfigPath "$cargoConfigPath.bak" -Force
    Write-Host "[backup] existing config saved to $cargoConfigPath.bak"
}
Set-Content -Path $cargoConfigPath -Value $configBody -Encoding UTF8
Write-Host "[wrote] $cargoConfigPath"

[Environment]::SetEnvironmentVariable("RUSTC_WRAPPER", "sccache", "User")
[Environment]::SetEnvironmentVariable("SCCACHE_DIR", $cacheDir, "User")
[Environment]::SetEnvironmentVariable("SCCACHE_CACHE_SIZE", $CacheSize, "User")
if ($pythonExe) {
    [Environment]::SetEnvironmentVariable("PYO3_PYTHON", $pythonExe, "User")
    Write-Host "[ok] PYO3_PYTHON=$pythonExe"
} else {
    Write-Warning "No local Python found; install one (e.g. 'uv python install 3.12') and set PYO3_PYTHON for bindings/python."
}

Write-Host "[done] Open a new shell and verify with: sccache --show-stats && cargo nextest --version"
