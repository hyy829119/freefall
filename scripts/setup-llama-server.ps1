#Requires -Version 5.1
<#
.SYNOPSIS
    One-click Windows setup for the optional local GUI grounding runtime (`llama-server.exe`).
.DESCRIPTION
    Automatically detects the best compatible backend on any Windows PC:
      1. NVIDIA GPU with driver >= 551.61 -> CUDA 12.4 + matching cudart DLLs
      2. AMD / Intel / older-driver NVIDIA with Vulkan -> Vulkan GPU build
      3. Office laptops / VMs / no Vulkan -> universal CPU build (x64 or ARM64)
    With automatic 3-tier fallback (CUDA -> Vulkan -> CPU), stale DLL cleanup on
    backend switches, GitHub -> China mirror failover, ZIP/Zip-Slip verification,
    and VC++ 2015-2022 runtime diagnostics.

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

# Verified known-good llama.cpp Windows release tag (used only if GitHub API & release pages are both unreachable).
$FALLBACK_LLAMA_TAG = "b13655"
$MIN_CUDA124_DRIVER = [Version]"551.61"
$STATUS_DLL_NOT_FOUND = -1073741515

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

function Test-HasVcRuntime {
    $sys32 = Join-Path $env:SystemRoot "System32"
    return (Test-Path (Join-Path $sys32 "vcruntime140.dll") -PathType Leaf)
}

function Test-HasVulkanRuntime {
    $sys32 = Join-Path $env:SystemRoot "System32"
    return (Test-Path (Join-Path $sys32 "vulkan-1.dll") -PathType Leaf)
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

function Test-LlamaServerReady([string]$dir, [string]$backendKind = "") {
    $exe = Join-Path $dir "llama-server.exe"
    if (-not (Test-Path $exe -PathType Leaf)) { return @{ Ok = $false; Code = 1; DllMissing = $false } }
    try {
        $prevPref = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        $out = & $exe --version 2>&1
        $code = $LASTEXITCODE
        $ErrorActionPreference = $prevPref
        if ($code -ne 0) {
            $dllMissing = ($code -eq $STATUS_DLL_NOT_FOUND)
            Write-WarnLine "llama-server.exe --version exited with code $code : $($out | Select-Object -First 2)"
            return @{ Ok = $false; Code = $code; DllMissing = $dllMissing }
        }
        # For CUDA/Vulkan builds, also probe --list-devices so incompatible drivers fail here instead of at runtime.
        if ($backendKind -in @("cuda", "vulkan")) {
            $prevPref2 = $ErrorActionPreference
            $ErrorActionPreference = "Continue"
            $devOut = (& $exe --list-devices 2>&1) -join "`n"
            $devCode = $LASTEXITCODE
            $ErrorActionPreference = $prevPref2
            if ($devCode -eq $STATUS_DLL_NOT_FOUND) {
                Write-WarnLine "llama-server.exe backend DLL missing when probing devices (code $devCode)."
                return @{ Ok = $false; Code = $devCode; DllMissing = $true }
            }
            if ($devCode -ne 0 -and $devOut -notmatch "unknown|invalid|unrecognized") {
                Write-WarnLine "llama-server.exe --list-devices failed with code $devCode for '$backendKind'; will fall back."
                return @{ Ok = $false; Code = $devCode; DllMissing = $false }
            }
            if ($devOut -match "CUDA driver version is insufficient|no CUDA-capable device is detected|ggml_cuda_init: failed") {
                Write-WarnLine "CUDA runtime probe failed on this driver/GPU; will fall back to next backend."
                return @{ Ok = $false; Code = 1; DllMissing = $false }
            }
            if ($backendKind -eq "cuda" -and $devOut -match "Available devices" -and $devOut -notmatch "CUDA\d*") {
                Write-WarnLine "CUDA build reported no usable CUDA device; will fall back to next backend."
                return @{ Ok = $false; Code = 1; DllMissing = $false }
            }
            if ($backendKind -eq "vulkan" -and $devOut -match "Available devices" -and $devOut -notmatch "Vulkan\d*") {
                Write-WarnLine "Vulkan build reported no usable Vulkan device; will fall back to CPU."
                return @{ Ok = $false; Code = 1; DllMissing = $false }
            }
        }
        return @{ Ok = $true; Code = 0; DllMissing = $false }
    } catch {
        Write-WarnLine "llama-server.exe check failed: $($_.Exception.Message)"
        return @{ Ok = $false; Code = 1; DllMissing = $false }
    }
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

function Clear-InstalledBinaries([string]$dir) {
    if (-not (Test-Path $dir)) { return }
    # Remove stale .exe/.dll from any previous backend (e.g. ggml-cuda.dll/cudart*.dll) before installing another backend.
    Get-ChildItem -Path $dir -File -ErrorAction SilentlyContinue | Where-Object {
        $_.Extension -in @(".exe", ".dll")
    } | ForEach-Object {
        Remove-Item -Path $_.FullName -Force -ErrorAction SilentlyContinue
    }
}

function Parse-DriverVersion([string]$raw) {
    if (-not $raw) { return $null }
    if ($raw.Trim() -match "^(\d+\.\d+(?:\.\d+)?)") {
        try { return [Version]$Matches[1] } catch { return $null }
    }
    return $null
}

function Get-GpuBackend {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -ieq "ARM64") { "arm64" } else { "x64" }
    $hasVulkan = Test-HasVulkanRuntime
    if ($arch -eq "arm64") {
        return @{ Kind = "cpu"; Arch = "arm64"; HasVulkan = $false; Label = "Windows ARM64 CPU" }
    }
    try {
        $smi = Get-Command "nvidia-smi.exe" -ErrorAction SilentlyContinue
        $smiPath = $null
        if ($smi) {
            $smiPath = $smi.Source
        } else {
            $sysSmi = Join-Path $env:SystemRoot "System32\nvidia-smi.exe"
            if (Test-Path $sysSmi) { $smiPath = $sysSmi }
        }
        if ($smiPath) {
            $row = (& $smiPath --query-gpu=name,driver_version --format=csv,noheader 2>$null | Select-Object -First 1)
            if ($row -and $row.Trim().Length -gt 0) {
                $parts = $row.Split(",")
                $gpuName = $parts[0].Trim()
                $drvRaw = if ($parts.Count -ge 2) { $parts[1].Trim() } else { "" }
                $drvVer = Parse-DriverVersion $drvRaw
                if ($drvVer -and ($drvVer -lt $MIN_CUDA124_DRIVER)) {
                    Write-WarnLine "NVIDIA driver $drvRaw is older than $MIN_CUDA124_DRIVER (required for CUDA 12.4); skipping CUDA."
                    if ($hasVulkan) {
                        return @{ Kind = "vulkan"; Arch = "x64"; HasVulkan = $true; Label = "Vulkan ($gpuName, driver $drvRaw < 551.61)" }
                    }
                    return @{ Kind = "cpu"; Arch = "x64"; HasVulkan = $false; Label = "CPU ($gpuName, driver $drvRaw < 551.61, no Vulkan)" }
                }
                $drvSuffix = if ($drvRaw) { ", driver $drvRaw" } else { "" }
                return @{ Kind = "cuda"; Arch = "x64"; HasVulkan = $hasVulkan; Label = "NVIDIA CUDA ($gpuName$drvSuffix)" }
            }
        }
    } catch {}
    if ($hasVulkan) {
        return @{ Kind = "vulkan"; Arch = "x64"; HasVulkan = $true; Label = "Vulkan (AMD / Intel / universal GPU)" }
    }
    return @{ Kind = "cpu"; Arch = "x64"; HasVulkan = $false; Label = "CPU (no NVIDIA GPU or vulkan-1.dll detected)" }
}

function Find-LocalArchives([string]$kind, [string]$arch) {
    $dirs = @(
        (Join-Path $env:USERPROFILE ".freefall\downloads"),
        (Join-Path $env:USERPROFILE "Downloads")
    )
    $mainPatterns = if ($arch -eq "arm64") {
        @("llama-*-bin-win-*-arm64.zip", "llama-*-bin-win-cpu-x64.zip")
    } elseif ($kind -eq "cuda") {
        @("llama-*-bin-win-cuda-*-x64.zip")
    } elseif ($kind -eq "vulkan") {
        @("llama-*-bin-win-vulkan-x64.zip")
    } else {
        @("llama-*-bin-win-cpu-x64.zip")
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

function Pick-AssetsFromRelease($assets, [string]$kind, [string]$arch) {
    $list = if ($assets -is [System.Array]) { $assets } elseif ($null -ne $assets) { @($assets) } else { @() }
    if ($list.Count -eq 0) { return @() }
    if ($arch -eq "arm64") {
        $arm = $list | Where-Object { $_.name -match "^llama-.*-bin-win-cpu-arm64\.zip$" } | Select-Object -First 1
        if (-not $arm) {
            $arm = $list | Where-Object { $_.name -match "^llama-.*-bin-win-.*-arm64\.zip$" } | Select-Object -First 1
        }
        if ($arm) { return @($arm.browser_download_url) }
        # Fall back to x64 CPU under Windows 11 Prism emulation if release omits arm64 build.
        $cpuX64 = $list | Where-Object { $_.name -match "^llama-.*-bin-win-cpu-x64\.zip$" } | Select-Object -First 1
        if ($cpuX64) { return @($cpuX64.browser_download_url) }
        return @()
    }
    if ($kind -eq "cuda") {
        # Prefer CUDA 12.4 x64 build + exact matching cudart runtime DLL pack.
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
        return @()
    }
    if ($kind -eq "vulkan") {
        $vk = $list | Where-Object { $_.name -match "^llama-.*-bin-win-vulkan-x64\.zip$" } | Select-Object -First 1
        if ($vk) { return @($vk.browser_download_url) }
        return @()
    }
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

function Resolve-LatestLlamaAssets([string]$kind, [string]$arch) {
    # Query recent releases (not `/releases/latest`, which can point to a non-binary tag like v1.2.0).
    # Note: In Windows PowerShell 5.1, `Invoke-RestMethod` emits JSON arrays as a single unenumerated object,
    # so `@(Invoke-RestMethod ...)` would wrap it as a 1-element nested array. Check `-is [System.Array]` instead.
    $apiUrl = "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=15"
    try {
        $rawReleases = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "Freefall-Setup" } -TimeoutSec 20
        $releases = if ($rawReleases -is [System.Array]) { $rawReleases } elseif ($null -ne $rawReleases) { @($rawReleases) } else { @() }
        foreach ($rel in $releases) {
            if ($rel.draft) { continue }
            $picked = @(Pick-AssetsFromRelease $rel.assets $kind $arch)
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
        if ($arch -eq "arm64") {
            return @("$base/llama-$tag-bin-win-cpu-arm64.zip")
        }
        if ($kind -eq "cuda") {
            return @(
                "$base/llama-$tag-bin-win-cuda-12.4-x64.zip",
                "$base/cudart-llama-bin-win-cuda-12.4-x64.zip"
            )
        }
        if ($kind -eq "vulkan") {
            return @("$base/llama-$tag-bin-win-vulkan-x64.zip")
        }
        return @("$base/llama-$tag-bin-win-cpu-x64.zip")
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
        # Clear previous backend DLLs before installing so e.g. stale ggml-cuda.dll never interferes with Vulkan/CPU.
        Clear-InstalledBinaries $installDir
        Get-ChildItem -Path $stage -Recurse -File | Where-Object {
            $_.Extension -in @(".exe", ".dll")
        } | ForEach-Object {
            Copy-Item -Path $_.FullName -Destination (Join-Path $installDir $_.Name) -Force
        }
    } finally {
        if (Test-Path $stage) { Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $stage }
    }
}

function Try-InstallBackend([string]$kind, [string]$arch, [string]$dlDir, [string]$installDir) {
    $archives = @(Find-LocalArchives $kind $arch)
    if ($archives.Count -gt 0) {
        Write-Step "Using verified pre-downloaded $kind archive(s)"
        foreach ($a in $archives) { Write-Ok $a }
    } else {
        Write-Step "Resolving latest llama.cpp Windows release ($kind / $arch)"
        $urls = @(Resolve-LatestLlamaAssets $kind $arch)
        if ($urls.Count -eq 0) {
            Write-WarnLine "No release assets resolved for backend '$kind'."
            return @{ Ok = $false; DllMissing = $false }
        }
        foreach ($u in $urls) {
            $name = Split-Path -Leaf ([Uri]$u).AbsolutePath
            $dest = Join-Path $dlDir $name
            if (-not (Download-WithMirrors $u $dest)) {
                Write-WarnLine "Failed to download $name from GitHub and China mirrors."
                return @{ Ok = $false; DllMissing = $false }
            }
            $archives += $dest
        }
    }

    Write-Step "Extracting $kind runtime to $installDir"
    try {
        Install-FromArchives $archives $installDir
    } catch {
        Write-WarnLine "Extraction failed for $kind : $($_.Exception.Message)"
        return @{ Ok = $false; DllMissing = $false }
    }

    Write-Step "Verifying llama-server.exe ($kind)"
    $check = Test-LlamaServerReady $installDir $kind
    return $check
}

Write-Host "============================================================" -ForegroundColor White
Write-Host " Freefall Local Grounding Runtime Setup (llama.cpp)" -ForegroundColor White
Write-Host " Target: $InstallDir" -ForegroundColor White
Write-Host "============================================================" -ForegroundColor White

$existingBackend = ""
if (Test-Path (Join-Path $InstallDir "ggml-cuda.dll") -PathType Leaf) {
    $existingBackend = "cuda"
} elseif (Test-Path (Join-Path $InstallDir "ggml-vulkan.dll") -PathType Leaf) {
    $existingBackend = "vulkan"
}
$existingCheck = Test-LlamaServerReady $InstallDir $existingBackend
if (-not $Force -and $existingCheck.Ok) {
    Write-Ok "Verified llama-server.exe already installed at $(Join-Path $InstallDir 'llama-server.exe')"
    exit 0
}

Write-Step "Detecting compute backend"
$gpu = Get-GpuBackend
Write-Host "    Backend: $($gpu.Label)"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$dlDir = Join-Path $env:USERPROFILE ".freefall\downloads"
New-Item -ItemType Directory -Force -Path $dlDir | Out-Null

# 3-tier fallback chain: CUDA -> Vulkan (if vulkan-1.dll present) -> CPU
$fallbackChain = switch ($gpu.Kind) {
    "cuda" {
        if ($gpu.HasVulkan) { @("cuda", "vulkan", "cpu") } else { @("cuda", "cpu") }
    }
    "vulkan" { @("vulkan", "cpu") }
    default { @("cpu") }
}

$installedKind = $null
$sawDllMissing = $false
foreach ($candidate in $fallbackChain) {
    $res = Try-InstallBackend $candidate $gpu.Arch $dlDir $InstallDir
    if ($res.Ok) {
        $installedKind = $candidate
        break
    }
    if ($res.DllMissing) { $sawDllMissing = $true }
    if ($candidate -ne $fallbackChain[-1]) {
        Write-WarnLine "Backend '$candidate' could not be verified on this PC; falling back to next compatible backend..."
    }
}

if (-not $installedKind) {
    if ($sawDllMissing -or -not (Test-HasVcRuntime)) {
        $vcUrl = if ($gpu.Arch -eq "arm64") { "https://aka.ms/vs/17/release/vc_redist.arm64.exe" } else { "https://aka.ms/vs/17/release/vc_redist.x64.exe" }
        Exit-WithPause 1 "llama-server.exe failed due to missing system DLLs (0xC0000135). Install Microsoft Visual C++ 2015-2022 Redistributable ($vcUrl) and retry."
    }
    Exit-WithPause 1 "Could not install a working llama-server.exe after trying ($($fallbackChain -join ' -> ')). Check network/antivirus or place a llama-*-bin-win-*.zip in Downloads and retry."
}

Write-Ok "Local grounding runtime ready ($installedKind): $(Join-Path $InstallDir 'llama-server.exe')"
exit 0
