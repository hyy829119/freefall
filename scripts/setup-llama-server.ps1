#Requires -Version 5.1
<#
.SYNOPSIS
    One-click Windows setup for the optional local GUI grounding runtime (`llama-server.exe`).
.DESCRIPTION
    Automatically detects the best compatible backend on any Windows PC:
      1. NVIDIA GPU with driver >= 551.61 -> CUDA 12.4 + matching cudart DLLs
      2. AMD / Intel / older-driver NVIDIA / ARM64 with Vulkan -> Vulkan GPU build
      3. Office laptops / VMs / no Vulkan -> universal CPU build (x64 or ARM64)
    With pinned llama.cpp release tag + mandatory SHA-256 verification on EVERY
    downloaded, cached, mirrored, or pre-downloaded archive (never extracts or
    executes an unverified binary), automatic 3-tier fallback (CUDA -> Vulkan -> CPU),
    stale DLL cleanup on backend switches, GitHub -> China mirror failover,
    ZIP/Zip-Slip verification, and VC++ 2015-2022 runtime diagnostics.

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

# Pinned ggml-org/llama.cpp Windows release and official SHA-256 checksums.
# Mirrors and pre-downloaded archives are ONLY accepted when their SHA-256 matches
# these pinned hashes exactly.
$PINNED_LLAMA_TAG = "b13655"
$PINNED_RELEASE_BASE = "https://github.com/ggml-org/llama.cpp/releases/download/$PINNED_LLAMA_TAG"
$PINNED_ASSET_SHA256 = @{
    "llama-b13655-bin-win-cuda-12.4-x64.zip"   = "4a5620a87580c2fda3828a5e090689b83903b1746599db5d51f5b8053f7c876e"
    "cudart-llama-bin-win-cuda-12.4-x64.zip"   = "8c79a9b226de4b3cacfd1f83d24f962d0773be79f1e7b75c6af4ded7e32ae1d6"
    "llama-b13655-bin-win-vulkan-x64.zip"      = "61fe6f444d2e2e818a89f4b61a2f549ea5ecda89ad79062b342c6be85e4590e9"
    "llama-b13655-bin-win-vulkan-arm64.zip"    = "c29d24d27aee33b7f476c1c4d37820bbbb920560bc3317d3fdf76589757f91cb"
    "llama-b13655-bin-win-cpu-x64.zip"         = "c54f9ad2789acad4ca09f4400195a44321156cb953627d6d836bce79d55b26e1"
    "llama-b13655-bin-win-cpu-arm64.zip"       = "5a0a4d47d9eaeaf49bf41263e165210619b089d8c0861808d47f55644ca2a098"
}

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

function Get-WindowsSystem32 {
    $sysRoot = if ($env:SystemRoot) { $env:SystemRoot } else { "C:\Windows" }
    return (Join-Path $sysRoot "System32")
}

function Test-HasVcRuntime {
    return (Test-Path (Join-Path (Get-WindowsSystem32) "vcruntime140.dll") -PathType Leaf)
}

function Test-HasVulkanRuntime {
    return (Test-Path (Join-Path (Get-WindowsSystem32) "vulkan-1.dll") -PathType Leaf)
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

function Test-ArchiveSha256([string]$path, [string]$expectedSha256) {
    if (-not $expectedSha256 -or ($expectedSha256 -notmatch '^[0-9a-fA-F]{64}$')) {
        return $false
    }
    if (-not (Test-Path $path -PathType Leaf)) { return $false }
    try {
        $actual = (Get-FileHash -Path $path -Algorithm SHA256).Hash.ToLowerInvariant()
        $want = $expectedSha256.ToLowerInvariant()
        if ($actual -ceq $want) {
            return $true
        }
        Write-WarnLine "SHA-256 mismatch for $(Split-Path -Leaf $path): expected $want, got $actual."
        return $false
    } catch {
        Write-WarnLine "Could not compute SHA-256 for $path : $($_.Exception.Message)"
        return $false
    }
}

function Test-VerifiedArchive([string]$path, [string]$expectedSha256) {
    return (Test-ValidZip $path) -and (Test-ArchiveSha256 $path $expectedSha256)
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
        if ($hasVulkan) {
            return @{ Kind = "vulkan"; Arch = "arm64"; HasVulkan = $true; Label = "Windows ARM64 Vulkan" }
        }
        return @{ Kind = "cpu"; Arch = "arm64"; HasVulkan = $false; Label = "Windows ARM64 CPU" }
    }
    try {
        # Prefer trusted system paths over user-writable PATH entries.
        $smiPath = $null
        $progFiles = if ($env:ProgramFiles) { $env:ProgramFiles } else { "C:\Program Files" }
        $smiCandidates = @(
            (Join-Path (Get-WindowsSystem32) "nvidia-smi.exe"),
            (Join-Path $progFiles "NVIDIA Corporation\NVSMI\nvidia-smi.exe")
        )
        foreach ($cand in $smiCandidates) {
            if ($cand -and (Test-Path $cand -PathType Leaf)) {
                $smiPath = $cand
                break
            }
        }
        if (-not $smiPath) {
            $smi = Get-Command "nvidia-smi.exe" -ErrorAction SilentlyContinue
            if ($smi) { $smiPath = $smi.Source }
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

function Get-PinnedAssets([string]$kind, [string]$arch) {
    $names = if ($arch -eq "arm64") {
        if ($kind -eq "vulkan") {
            @("llama-$PINNED_LLAMA_TAG-bin-win-vulkan-arm64.zip")
        } else {
            @("llama-$PINNED_LLAMA_TAG-bin-win-cpu-arm64.zip")
        }
    } elseif ($kind -eq "cuda") {
        @(
            "llama-$PINNED_LLAMA_TAG-bin-win-cuda-12.4-x64.zip",
            "cudart-llama-bin-win-cuda-12.4-x64.zip"
        )
    } elseif ($kind -eq "vulkan") {
        @("llama-$PINNED_LLAMA_TAG-bin-win-vulkan-x64.zip")
    } else {
        @("llama-$PINNED_LLAMA_TAG-bin-win-cpu-x64.zip")
    }

    $specs = @()
    foreach ($name in $names) {
        if (-not $PINNED_ASSET_SHA256.ContainsKey($name)) {
            throw "Internal error: missing pinned SHA-256 for $name"
        }
        $specs += [PSCustomObject]@{
            Name   = $name
            Url    = "$PINNED_RELEASE_BASE/$name"
            Sha256 = $PINNED_ASSET_SHA256[$name]
        }
    }
    return $specs
}

function Find-VerifiedLocalArchive([string]$fileName, [string]$expectedSha256) {
    $dirs = @(
        (Join-Path $env:USERPROFILE ".freefall\downloads"),
        (Join-Path $env:USERPROFILE "Downloads")
    )
    foreach ($d in $dirs) {
        $cand = Join-Path $d $fileName
        if (-not (Test-Path $cand -PathType Leaf)) { continue }
        if (Test-VerifiedArchive $cand $expectedSha256) {
            return $cand
        }
        Write-WarnLine "Ignoring unverified local file (SHA-256 mismatch): $cand"
    }
    return $null
}

function Download-WithMirrors([string]$url, [string]$dest, [string]$expectedSha256) {
    if (Test-Path $dest -PathType Leaf) {
        if (Test-VerifiedArchive $dest $expectedSha256) {
            Write-Ok "Reusing SHA-256 verified local archive: $dest"
            return $true
        }
        Write-WarnLine "Cached archive failed SHA-256 check; removing and re-downloading: $dest"
        Remove-Item -Force -ErrorAction SilentlyContinue $dest
    }
    $part = "$dest.part"
    $candidates = @(
        $url,
        "https://ghfast.top/$url",
        "https://ghproxy.net/$url",
        "https://gh-proxy.com/$url"
    )
    # Prefer inbox System32\curl.exe over any user-writable PATH entry.
    $sysCurl = Join-Path (Get-WindowsSystem32) "curl.exe"
    $curlExe = if (Test-Path $sysCurl -PathType Leaf) {
        $sysCurl
    } else {
        $cmd = Get-Command "curl.exe" -ErrorAction SilentlyContinue
        if ($cmd) { $cmd.Source } else { $null }
    }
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
            if ($curlExe) {
                & $curlExe -L -C - --fail --connect-timeout 10 --speed-limit 20480 --speed-time 15 --max-time 600 --retry 2 --retry-delay 2 --progress-bar -o $part $u
                if ($LASTEXITCODE -eq 0 -and (Test-VerifiedArchive $part $expectedSha256)) {
                    Move-Item -Force $part $dest
                    Write-Ok "SHA-256 verified: $(Split-Path -Leaf $dest)"
                    return $true
                }
            } else {
                Invoke-WebRequest -Uri $u -OutFile $part -UseBasicParsing -TimeoutSec 180
                if (Test-VerifiedArchive $part $expectedSha256) {
                    Move-Item -Force $part $dest
                    Write-Ok "SHA-256 verified: $(Split-Path -Leaf $dest)"
                    return $true
                }
            }
            Write-WarnLine "Downloaded file failed ZIP/SHA-256 verification; discarding and trying next mirror..."
            Remove-Item -Force -ErrorAction SilentlyContinue $part
        } catch {
            Write-WarnLine "Download attempt failed: $($_.Exception.Message)"
            Remove-Item -Force -ErrorAction SilentlyContinue $part
        }
    }
    return $false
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

function Install-FromArchives($verifiedPairs, [string]$installDir) {
    $stage = Join-Path $installDir (".stage-" + $PID)
    if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    try {
        foreach ($item in @($verifiedPairs)) {
            # Defense in depth: re-verify SHA-256 right before extraction.
            if (-not (Test-VerifiedArchive $item.Path $item.Sha256)) {
                throw "Refusing to extract unverified archive: $($item.Path)"
            }
            Expand-ZipSafely $item.Path $stage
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
    Write-Step "Preparing pinned llama.cpp $PINNED_LLAMA_TAG ($kind / $arch)"
    $specs = @(Get-PinnedAssets $kind $arch)
    if ($specs.Count -eq 0) {
        Write-WarnLine "No pinned assets configured for backend '$kind/$arch'."
        return @{ Ok = $false; DllMissing = $false }
    }

    $verifiedPairs = @()
    foreach ($spec in $specs) {
        $localHit = Find-VerifiedLocalArchive $spec.Name $spec.Sha256
        if ($localHit) {
            Write-Ok "Using SHA-256 verified local archive: $localHit"
            $verifiedPairs += [PSCustomObject]@{ Path = $localHit; Sha256 = $spec.Sha256 }
            continue
        }
        $dest = Join-Path $dlDir $spec.Name
        if (-not (Download-WithMirrors $spec.Url $dest $spec.Sha256)) {
            Write-WarnLine "Failed to download a SHA-256 verified copy of $($spec.Name) from GitHub and mirrors."
            return @{ Ok = $false; DllMissing = $false }
        }
        $verifiedPairs += [PSCustomObject]@{ Path = $dest; Sha256 = $spec.Sha256 }
    }

    Write-Step "Extracting verified $kind runtime to $installDir"
    try {
        Install-FromArchives $verifiedPairs $installDir
    } catch {
        Write-WarnLine "Extraction failed for $kind : $($_.Exception.Message)"
        return @{ Ok = $false; DllMissing = $false }
    }

    Write-Step "Verifying llama-server.exe ($kind)"
    $check = Test-LlamaServerReady $installDir $kind
    return $check
}

Write-Host "============================================================" -ForegroundColor White
Write-Host " Freefall Local Grounding Runtime Setup (llama.cpp $PINNED_LLAMA_TAG)" -ForegroundColor White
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
    Exit-WithPause 1 "Could not install a SHA-256 verified llama-server.exe ($PINNED_LLAMA_TAG) after trying ($($fallbackChain -join ' -> ')). Check network/antivirus or place the matching llama-$PINNED_LLAMA_TAG-bin-win-*.zip in Downloads and retry."
}

Write-Ok "Local grounding runtime ready ($installedKind): $(Join-Path $InstallDir 'llama-server.exe')"
exit 0
