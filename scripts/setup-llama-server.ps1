#Requires -Version 5.1
<#
.SYNOPSIS
    One-click Windows setup for the optional local GUI grounding runtime (`llama-server.exe`).
.DESCRIPTION
    Downloads the official ggml-org/llama.cpp Windows release (CUDA + matching cudart DLLs
    when an NVIDIA GPU is detected, with automatic Vulkan/CPU fallback), trying official
    GitHub first and automatically falling back to China GitHub mirrors. Also reuses any
    pre-downloaded `llama-*.zip` (plus matching `cudart-*.zip`) found in Downloads or
    `%USERPROFILE%\.freefall\downloads`.

    Installs cleanly into `%USERPROFILE%\.freefall\llama-cpp\` without touching system PATH.
#>

param(
    [string]$InstallDir = (Join-Path $env:USERPROFILE ".freefall\llama-cpp"),
    [switch]$Force,
    [switch]$NonInteractive
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
Add-Type -AssemblyName System.IO.Compression.FileSystem

function Write-Step([string]$msg) {
    Write-Host "`n==> $msg" -ForegroundColor Cyan
}

function Write-Ok([string]$msg) {
    Write-Host "    [OK] $msg" -ForegroundColor Green
}

function Write-WarnLine([string]$msg) {
    Write-Host "    [WARN] $msg" -ForegroundColor Yellow
}

function Exit-WithPause([int]$code, [string]$reason = "") {
    if ($code -ne 0 -and $reason) {
        Write-Host "`n[ERROR] $reason" -ForegroundColor Red
    }
    if ($code -ne 0 -and -not $NonInteractive -and $Host.Name -eq "ConsoleHost" -and -not $env:CI) {
        try {
            Read-Host "Setup failed (exit $code). Press Enter to close this window" | Out-Null
        } catch {}
    }
    exit $code
}

function Test-ValidZip([string]$path) {
    if (-not (Test-Path $path -PathType Leaf)) { return $false }
    try {
        $fi = Get-Item $path
        if ($fi.Length -lt 102400) { return $false }
        $fs = [System.IO.File]::OpenRead($path)
        try {
            $sig = New-Object byte[] 2
            $n = $fs.Read($sig, 0, 2)
            if ($n -ne 2 -or $sig[0] -ne 0x50 -or $sig[1] -ne 0x4B) { return $false }
        } finally {
            $fs.Close()
        }
        $zip = [System.IO.Compression.ZipFile]::OpenRead($path)
        try {
            return ($zip.Entries.Count -gt 0)
        } finally {
            $zip.Dispose()
        }
    } catch {
        return $false
    }
}

function Test-LlamaServerReady([string]$dir) {
    $exe = Join-Path $dir "llama-server.exe"
    if (-not (Test-Path $exe -PathType Leaf)) { return $false }
    try {
        $prevPref = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        $out = & $exe --version 2>&1
        $code = $LASTEXITCODE
        $ErrorActionPreference = $prevPref
        if ($code -eq 0) {
            return $true
        }
        Write-WarnLine "llama-server.exe --version exited with code $code : $($out | Select-Object -First 2)"
    } catch {
        Write-WarnLine "llama-server.exe check failed: $($_.Exception.Message)"
    }
    return $false
}

function Stop-InstalledLlamaServer([string]$dir) {
    $target = [System.IO.Path]::GetFullPath((Join-Path $dir "llama-server.exe"))
    try {
        Get-Process -Name "llama-server" -ErrorAction SilentlyContinue | ForEach-Object {
            try {
                if ($_.Path -and ([System.IO.Path]::GetFullPath($_.Path) -ieq $target)) {
                    Write-WarnLine "Stopping running llama-server.exe in $dir before updating..."
                    Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
                    Start-Sleep -Milliseconds 300
                }
            } catch {}
        }
    } catch {}
}

function Get-GpuBackend {
    try {
        $smi = Get-Command "nvidia-smi.exe" -ErrorAction SilentlyContinue
        if ($smi) { $smiPath = $smi.Source } else {
            $sysSmi = Join-Path $env:SystemRoot "System32\nvidia-smi.exe"
            if (Test-Path $sysSmi) { $smiPath = $sysSmi }
        }
        if ($smiPath) {
            $gpuName = (& $smiPath --query-gpu=name --format=csv,noheader 2>$null | Select-Object -First 1)
            if ($gpuName -and $gpuName.Trim().Length -gt 0) {
                return @{ Kind = "cuda"; Label = "NVIDIA CUDA ($($gpuName.Trim()))" }
            }
        }
    } catch {}
    return @{ Kind = "vulkan"; Label = "Vulkan / CPU (no NVIDIA GPU detected)" }
}

function Find-LocalArchives([string]$kind) {
    $dirs = @(
        (Join-Path $env:USERPROFILE ".freefall\downloads"),
        (Join-Path $env:USERPROFILE "Downloads")
    )
    $mainPatterns = if ($kind -eq "cuda") {
        @("llama-*-bin-win-cuda-*-x64.zip", "llama-*-bin-win-vulkan-x64.zip")
    } else {
        @("llama-*-bin-win-vulkan-x64.zip", "llama-*-bin-win-cpu-x64.zip")
    }
    $mainZip = $null
    foreach ($pat in $mainPatterns) {
        foreach ($d in $dirs) {
            if (-not (Test-Path $d)) { continue }
            $hit = Get-ChildItem -Path $d -Filter $pat -File -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending | Select-Object -First 1
            if ($hit -and (Test-ValidZip $hit.FullName)) {
                $mainZip = $hit
                break
            }
        }
        if ($mainZip) { break }
    }
    if (-not $mainZip) { return @() }

    $found = @($mainZip.FullName)
    if ($mainZip.Name -match "bin-win-cuda-(\d+\.\d+)-x64\.zip$") {
        $cudaVer = $Matches[1]
        $rtPatterns = @("cudart-llama-bin-win-cuda-$cudaVer-x64.zip", "cudart-llama-bin-win-cuda-*-x64.zip")
        foreach ($rpat in $rtPatterns) {
            $rtHit = $null
            foreach ($d in $dirs) {
                if (-not (Test-Path $d)) { continue }
                $cand = Get-ChildItem -Path $d -Filter $rpat -File -ErrorAction SilentlyContinue |
                    Sort-Object LastWriteTime -Descending | Select-Object -First 1
                if ($cand -and (Test-ValidZip $cand.FullName)) {
                    $rtHit = $cand
                    break
                }
            }
            if ($rtHit) {
                $found += $rtHit.FullName
                break
            }
        }
    }
    return $found
}

function Download-WithMirrors([string]$url, [string]$dest) {
    if (Test-ValidZip $dest) {
        Write-Ok "Reusing verified local archive: $dest"
        return $true
    }
    $part = "$dest.part"
    $candidates = @(
        $url,
        "https://ghfast.top/$url",
        "https://ghproxy.net/$url",
        "https://gh-proxy.com/$url"
    )
    $curl = Get-Command "curl.exe" -ErrorAction SilentlyContinue
    foreach ($u in $candidates) {
        Write-Host "    Downloading: $u"
        try {
            # Clear stale non-ZIP partial file before switching hosts so mirrors never concatenate corrupt bytes.
            if (Test-Path $part) {
                $okHeader = $false
                try {
                    $fs = [System.IO.File]::OpenRead($part)
                    try {
                        $sig = New-Object byte[] 2
                        if ($fs.Read($sig, 0, 2) -eq 2 -and $sig[0] -eq 0x50 -and $sig[1] -eq 0x4B) {
                            $okHeader = $true
                        }
                    } finally { $fs.Close() }
                } catch {}
                if (-not $okHeader) { Remove-Item -Force -ErrorAction SilentlyContinue $part }
            }
            if ($curl) {
                & $curl.Source -L -C - --fail --connect-timeout 10 --speed-limit 20480 --speed-time 15 --max-time 600 --retry 1 --progress-bar -o $part $u
                if ($LASTEXITCODE -eq 0 -and (Test-ValidZip $part)) {
                    Move-Item -Force $part $dest
                    return $true
                }
            } else {
                Invoke-WebRequest -Uri $u -OutFile $part -UseBasicParsing -TimeoutSec 180
                if (Test-ValidZip $part) {
                    Move-Item -Force $part $dest
                    return $true
                }
            }
            Write-WarnLine "Downloaded file failed ZIP integrity verification; trying next mirror..."
            Remove-Item -Force -ErrorAction SilentlyContinue $part
        } catch {
            Write-WarnLine "Download attempt failed: $($_.Exception.Message)"
        }
    }
    return $false
}

# Verified known-good llama.cpp Windows release tag (used only if GitHub API & release page are both blocked/rate-limited).
$FALLBACK_LLAMA_TAG = "b13655"

function Pick-AssetsFromRelease($assets, [string]$kind) {
    $list = @($assets)
    if ($list.Count -eq 0) { return @() }
    if ($kind -eq "cuda") {
        # Prefer CUDA 12.4 x64 build + exact matching cudart runtime DLL pack (broadest driver compatibility incl. RTX 5060).
        $main = $list | Where-Object { $_.name -match "^llama-.*-bin-win-cuda-12\.4-x64\.zip$" } | Select-Object -First 1
        if (-not $main) {
            $main = $list | Where-Object { $_.name -match "^llama-.*-bin-win-cuda-(\d+\.\d+)-x64\.zip$" } | Select-Object -First 1
        }
        if ($main) {
            $urls = @($main.browser_download_url)
            if ($main.name -match "bin-win-cuda-(\d+\.\d+)-x64\.zip$") {
                $verEsc = [Regex]::Escape($Matches[1])
                $cudart = $list | Where-Object { $_.name -match "^cudart-llama-bin-win-cuda-$verEsc-x64\.zip$" } | Select-Object -First 1
                if ($cudart) { $urls += $cudart.browser_download_url }
            }
            return $urls
        }
    }
    $vk = $list | Where-Object { $_.name -match "^llama-.*-bin-win-vulkan-x64\.zip$" } | Select-Object -First 1
    if ($vk) { return @($vk.browser_download_url) }
    $cpu = $list | Where-Object { $_.name -match "^llama-.*-bin-win-cpu-x64\.zip$" } | Select-Object -First 1
    if ($cpu) { return @($cpu.browser_download_url) }
    return @()
}

function Resolve-ReleaseTagFallback {
    # Scan the releases page (official + China mirrors) for the newest `bNNNN` binary build tag.
    $pages = @(
        "https://github.com/ggml-org/llama.cpp/releases",
        "https://ghfast.top/https://github.com/ggml-org/llama.cpp/releases",
        "https://gh-proxy.com/https://github.com/ggml-org/llama.cpp/releases"
    )
    foreach ($u in $pages) {
        try {
            $html = Invoke-WebRequest -Uri $u -Headers @{ "User-Agent" = "Freefall-Setup" } -UseBasicParsing -TimeoutSec 15
            if ($html.Content -match "/releases/tag/(b\d{4,6})") {
                return $Matches[1]
            }
        } catch {}
    }
    Write-WarnLine "GitHub release index unavailable; using pinned verified release tag $FALLBACK_LLAMA_TAG."
    return $FALLBACK_LLAMA_TAG
}

function Resolve-LatestLlamaAssets([string]$kind) {
    # Query recent releases (not `/releases/latest`, which can point to a non-binary tag like v1.2.0).
    $apiUrl = "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=15"
    try {
        $releases = @(Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "Freefall-Setup" } -TimeoutSec 20)
        foreach ($rel in $releases) {
            if ($rel.draft) { continue }
            $picked = @(Pick-AssetsFromRelease $rel.assets $kind)
            if ($picked.Count -gt 0) {
                Write-Ok "Resolved release $($rel.tag_name) ($($picked.Count) archive(s))"
                return $picked
            }
        }
        Write-WarnLine "No Windows binary assets found in recent GitHub API releases; falling back to build tag probe..."
    } catch {
        Write-WarnLine "GitHub API release query failed: $($_.Exception.Message)"
    }

    $tag = Resolve-ReleaseTagFallback
    if ($tag) {
        $base = "https://github.com/ggml-org/llama.cpp/releases/download/$tag"
        if ($kind -eq "cuda") {
            return @(
                "$base/llama-$tag-bin-win-cuda-12.4-x64.zip",
                "$base/cudart-llama-bin-win-cuda-12.4-x64.zip"
            )
        }
        return @("$base/llama-$tag-bin-win-vulkan-x64.zip")
    }
    return @()
}

function Expand-ZipSafely([string]$zipPath, [string]$destDir) {
    $destFull = [System.IO.Path]::GetFullPath($destDir)
    if (-not $destFull.EndsWith([System.IO.Path]::DirectorySeparatorChar)) {
        $destFull += [System.IO.Path]::DirectorySeparatorChar
    }
    $zip = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
    try {
        foreach ($entry in $zip.Entries) {
            if ([string]::IsNullOrEmpty($entry.Name)) { continue }
            $target = [System.IO.Path]::GetFullPath((Join-Path $destDir $entry.FullName))
            if (-not $target.StartsWith($destFull, [System.StringComparison]::OrdinalIgnoreCase)) {
                throw "Refusing unsafe ZIP entry outside target folder: $($entry.FullName)"
            }
            $parent = Split-Path -Parent $target
            if ($parent -and -not (Test-Path $parent)) {
                New-Item -ItemType Directory -Force -Path $parent | Out-Null
            }
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $target, $true)
        }
    } finally {
        $zip.Dispose()
    }
}

function Install-FromArchives([string[]]$archives, [string]$installDir) {
    $stage = Join-Path $installDir (".stage-" + $PID)
    if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    try {
        foreach ($zip in $archives) {
            Expand-ZipSafely $zip $stage
        }
        $exe = Get-ChildItem -Path $stage -Filter "llama-server.exe" -Recurse -File | Select-Object -First 1
        if (-not $exe) {
            throw "llama-server.exe was not found inside the downloaded archive(s)."
        }
        Stop-InstalledLlamaServer $installDir
        # Copy executable + all DLLs from extracted staging tree into $installDir root so DLL lookup always succeeds.
        Get-ChildItem -Path $stage -Recurse -File | Where-Object {
            $_.Extension -in @(".exe", ".dll")
        } | ForEach-Object {
            Copy-Item -Path $_.FullName -Destination (Join-Path $installDir $_.Name) -Force
        }
    } finally {
        if (Test-Path $stage) { Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $stage }
    }
}

Write-Host "============================================================" -ForegroundColor White
Write-Host " Freefall Local Grounding Runtime Setup (llama.cpp)" -ForegroundColor White
Write-Host " Target: $InstallDir" -ForegroundColor White
Write-Host "============================================================" -ForegroundColor White

if (-not $Force -and (Test-LlamaServerReady $InstallDir)) {
    Write-Ok "Verified llama-server.exe already installed at $(Join-Path $InstallDir 'llama-server.exe')"
    exit 0
}

Write-Step "Detecting compute backend"
$gpu = Get-GpuBackend
Write-Host "    Backend: $($gpu.Label)"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$dlDir = Join-Path $env:USERPROFILE ".freefall\downloads"
New-Item -ItemType Directory -Force -Path $dlDir | Out-Null

$archives = @(Find-LocalArchives $gpu.Kind)
if ($archives.Count -gt 0) {
    Write-Step "Using verified pre-downloaded archive(s)"
    foreach ($a in $archives) { Write-Ok $a }
} else {
    Write-Step "Resolving latest llama.cpp Windows release ($($gpu.Kind))"
    $urls = @(Resolve-LatestLlamaAssets $gpu.Kind)
    if ($urls.Count -eq 0) {
        Exit-WithPause 1 "Could not resolve llama.cpp release assets. Download llama-*-bin-win-cuda-12.4-x64.zip (+ cudart zip) or llama-*-bin-win-vulkan-x64.zip into Downloads and re-run."
    }
    foreach ($u in $urls) {
        $name = Split-Path -Leaf ([Uri]$u).AbsolutePath
        $dest = Join-Path $dlDir $name
        if (-not (Download-WithMirrors $u $dest)) {
            Exit-WithPause 1 "Failed to download $name from GitHub and China mirrors."
        }
        $archives += $dest
    }
}

Write-Step "Extracting llama-server runtime to $InstallDir"
try {
    Install-FromArchives $archives $InstallDir
} catch {
    Exit-WithPause 1 $_.Exception.Message
}

Write-Step "Verifying llama-server.exe"
if (-not (Test-LlamaServerReady $InstallDir)) {
    if ($gpu.Kind -eq "cuda") {
        Write-WarnLine "CUDA llama-server build failed verification (driver/cudart mismatch). Falling back to universal Vulkan build..."
        $vkUrls = @(Resolve-LatestLlamaAssets "vulkan")
        $vkArchives = @()
        foreach ($u in $vkUrls) {
            $name = Split-Path -Leaf ([Uri]$u).AbsolutePath
            $dest = Join-Path $dlDir $name
            if (Download-WithMirrors $u $dest) {
                $vkArchives += $dest
            }
        }
        if ($vkArchives.Count -gt 0) {
            try {
                Install-FromArchives $vkArchives $InstallDir
            } catch {
                Exit-WithPause 1 "Vulkan fallback extraction failed: $($_.Exception.Message)"
            }
        }
    }
    if (-not (Test-LlamaServerReady $InstallDir)) {
        Exit-WithPause 1 "llama-server.exe verification failed. Check NVIDIA driver / Visual C++ Redistributable and retry."
    }
}

Write-Ok "Local grounding runtime ready: $(Join-Path $InstallDir 'llama-server.exe')"
exit 0
