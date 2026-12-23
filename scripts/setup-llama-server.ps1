#Requires -Version 5.1
<#
.SYNOPSIS
    One-click Windows setup for the optional local GUI grounding runtime (`llama-server.exe`).
.DESCRIPTION
    Downloads the official ggml-org/llama.cpp Windows release (CUDA when an NVIDIA GPU
    is detected, otherwise Vulkan/CPU), trying official GitHub first and automatically
    falling back to China GitHub mirrors. Also reuses any pre-downloaded `llama-*.zip`
    found in Downloads or `%USERPROFILE%\.freefall\downloads`.

    Installs cleanly into `%USERPROFILE%\.freefall\llama-cpp\` without touching system PATH.
#>

param(
    [string]$InstallDir = (Join-Path $env:USERPROFILE ".freefall\llama-cpp"),
    [switch]$Force
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Write-Step([string]$msg) {
    Write-Host "`n==> $msg" -ForegroundColor Cyan
}

function Write-Ok([string]$msg) {
    Write-Host "    [OK] $msg" -ForegroundColor Green
}

function Write-WarnLine([string]$msg) {
    Write-Host "    [WARN] $msg" -ForegroundColor Yellow
}

function Get-GpuBackend {
    try {
        $smi = Get-Command "nvidia-smi.exe" -ErrorAction SilentlyContinue
        if (-not $smi) {
            $sysSmi = Join-Path $env:SystemRoot "System32\nvidia-smi.exe"
            if (Test-Path $sysSmi) { $smi = $sysSmi }
        }
        if ($smi) {
            $gpuName = (& $smi --query-gpu=name --format=csv,noheader 2>$null | Select-Object -First 1)
            if ($gpuName -and $gpuName.Trim().Length -gt 0) {
                return @{ Kind = "cuda"; Label = "NVIDIA CUDA ($($gpuName.Trim()))" }
            }
        }
    } catch {}
    return @{ Kind = "vulkan"; Label = "Vulkan / CPU (no NVIDIA GPU detected)" }
}

function Find-LocalArchive([string]$kind) {
    $dirs = @(
        (Join-Path $env:USERPROFILE ".freefall\downloads"),
        (Join-Path $env:USERPROFILE "Downloads")
    )
    $patterns = if ($kind -eq "cuda") {
        @("llama-*-bin-win-cuda-*-x64.zip", "cudart-llama-bin-win-cuda-*-x64.zip", "llama-*-bin-win-vulkan-x64.zip")
    } else {
        @("llama-*-bin-win-vulkan-x64.zip", "llama-*-bin-win-cpu-x64.zip")
    }
    foreach ($d in $dirs) {
        if (-not (Test-Path $d)) { continue }
        foreach ($pat in $patterns) {
            $hit = Get-ChildItem -Path $d -Filter $pat -File -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending | Select-Object -First 1
            if ($hit -and $hit.Length -gt 1MB) {
                return $hit.FullName
            }
        }
    }
    return $null
}

function Download-WithMirrors([string]$url, [string]$dest) {
    $candidates = @(
        $url,
        "https://ghfast.top/$url",
        "https://gh-proxy.com/$url"
    )
    $curl = Get-Command "curl.exe" -ErrorAction SilentlyContinue
    foreach ($u in $candidates) {
        Write-Host "    Downloading: $u"
        try {
            if ($curl) {
                & $curl.Source -L -C - --fail --connect-timeout 15 --retry 2 --progress-bar -o $dest $u
                if ($LASTEXITCODE -eq 0 -and (Test-Path $dest) -and (Get-Item $dest).Length -gt 1MB) {
                    return $true
                }
            } else {
                Invoke-WebRequest -Uri $u -OutFile $dest -UseBasicParsing -TimeoutSec 120
                if ((Test-Path $dest) -and (Get-Item $dest).Length -gt 1MB) {
                    return $true
                }
            }
        } catch {
            Write-WarnLine "Download attempt failed: $($_.Exception.Message)"
        }
    }
    return $false
}

function Resolve-LatestLlamaAssets([string]$kind) {
    $apiUrls = @(
        "https://api.github.com/repos/ggml-org/llama.cpp/releases/latest"
    )
    foreach ($api in $apiUrls) {
        try {
            $resp = Invoke-RestMethod -Uri $api -Headers @{ "User-Agent" = "Freefall-Setup" } -TimeoutSec 20
            $assets = @($resp.assets)
            if ($kind -eq "cuda") {
                # Prefer CUDA 12.4 x64 build + matching cudart runtime DLL pack.
                $main = $assets | Where-Object { $_.name -match "^llama-.*-bin-win-cuda-12\.4-x64\.zip$" } | Select-Object -First 1
                if (-not $main) {
                    $main = $assets | Where-Object { $_.name -match "^llama-.*-bin-win-cuda-.*-x64\.zip$" } | Select-Object -First 1
                }
                $cudart = $assets | Where-Object { $_.name -match "^cudart-llama-bin-win-cuda-12\.4-x64\.zip$" } | Select-Object -First 1
                if (-not $cudart) {
                    $cudart = $assets | Where-Object { $_.name -match "^cudart-llama-bin-win-cuda-.*-x64\.zip$" } | Select-Object -First 1
                }
                if ($main) {
                    $urls = @($main.browser_download_url)
                    if ($cudart) { $urls += $cudart.browser_download_url }
                    return $urls
                }
            }
            $vk = $assets | Where-Object { $_.name -match "^llama-.*-bin-win-vulkan-x64\.zip$" } | Select-Object -First 1
            if ($vk) { return @($vk.browser_download_url) }
            $cpu = $assets | Where-Object { $_.name -match "^llama-.*-bin-win-cpu-x64\.zip$" } | Select-Object -First 1
            if ($cpu) { return @($cpu.browser_download_url) }
        } catch {
            Write-WarnLine "GitHub release query failed: $($_.Exception.Message)"
        }
    }
    return @()
}

Write-Host "============================================================" -ForegroundColor White
Write-Host " Freefall Local Grounding Runtime Setup (llama.cpp)" -ForegroundColor White
Write-Host " Target: $InstallDir" -ForegroundColor White
Write-Host "============================================================" -ForegroundColor White

$existingExe = Join-Path $InstallDir "llama-server.exe"
if (-not $Force -and (Test-Path $existingExe)) {
    Write-Ok "llama-server.exe already installed at $existingExe"
    exit 0
}

Write-Step "Detecting compute backend"
$gpu = Get-GpuBackend
Write-Host "    Backend: $($gpu.Label)"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$dlDir = Join-Path $env:USERPROFILE ".freefall\downloads"
New-Item -ItemType Directory -Force -Path $dlDir | Out-Null

$archives = @()
$localHit = Find-LocalArchive $gpu.Kind
if ($localHit) {
    Write-Step "Using pre-downloaded archive"
    Write-Ok $localHit
    $archives += $localHit
} else {
    Write-Step "Resolving latest llama.cpp Windows release"
    $urls = Resolve-LatestLlamaAssets $gpu.Kind
    if ($urls.Count -eq 0) {
        Write-Host "[ERROR] Could not resolve llama.cpp release assets. Download llama-*-bin-win-cuda-12.4-x64.zip (or vulkan-x64.zip) into Downloads and re-run." -ForegroundColor Red
        exit 1
    }
    foreach ($u in $urls) {
        $name = Split-Path -Leaf ([Uri]$u).AbsolutePath
        $dest = Join-Path $dlDir $name
        if (-not (Download-WithMirrors $u $dest)) {
            Write-Host "[ERROR] Failed to download $name from GitHub and mirrors." -ForegroundColor Red
            exit 1
        }
        $archives += $dest
    }
}

Write-Step "Extracting llama-server runtime to $InstallDir"
foreach ($zip in $archives) {
    Expand-Archive -Path $zip -DestinationPath $InstallDir -Force
}

$exe = Get-ChildItem -Path $InstallDir -Filter "llama-server.exe" -Recurse -File | Select-Object -First 1
if (-not $exe) {
    Write-Host "[ERROR] llama-server.exe was not found after extraction." -ForegroundColor Red
    exit 1
}
if ($exe.DirectoryName -ne $InstallDir) {
    Get-ChildItem -Path $exe.DirectoryName -File | ForEach-Object {
        Copy-Item -Path $_.FullName -Destination (Join-Path $InstallDir $_.Name) -Force
    }
}

Write-Step "Verifying llama-server.exe"
$verOut = & (Join-Path $InstallDir "llama-server.exe") --version 2>&1
if ($LASTEXITCODE -ne 0) {
    Write-Host "[ERROR] llama-server.exe verification failed: $verOut" -ForegroundColor Red
    exit 1
}
Write-Ok "Local grounding runtime ready: $(Join-Path $InstallDir 'llama-server.exe')"
exit 0
