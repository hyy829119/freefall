<#
.SYNOPSIS
  Install the built Freefall MSI, check what a user sees, then remove it.

.DESCRIPTION
  For a throwaway Windows machine (the msi CI job), run as administrator. It
  installs the MSI silently and checks:
  - Apps and features lists Freefall (an uninstall entry named Freefall, with
    its version and the uninstall command);
  - the Start menu entry "Freefall" opens bin\freefall-app.exe, and
    "Freefall (command line)" points at freefall.cmd in the install folder;
  - the installed files are there, and the installed brain imports, with the
    parts of pywin32 that mcp uses and local-stt (onnxruntime / onnx_asr);
  - the exact installed client and bundled brain complete a loopback --fake
    handshake without a task or real capture;
  - bin\ is on the machine PATH, and freefall-brain.cmd and freefall-windows.exe
    found by name there are the installed ones;
  - removing it takes away the entry, the Start menu/Desktop entries, the folder
    and the PATH entry (attempted even if a check fails).
  Both msiexec logs are written next to the MSI.

.EXAMPLE
  pwsh clients/windows/packaging/check-msi.ps1 -Msi clients/windows/packaging/out/Freefall-0.5.0-x64.msi
#>
param(
  [Parameter(Mandatory = $true)] [string] $Msi,
  # Default: the version in the file name build-msi.ps1 gives it.
  [string] $Version = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$Msi = (Resolve-Path -LiteralPath $Msi).Path
if (-not $Version) {
  if ((Split-Path -Leaf $Msi) -notmatch '^Freefall-(\d+\.\d+\.\d+)-x64\.msi$') { throw "pass -Version: no version in the file name $Msi" }
  $Version = $Matches[1]
}
$Logs = Split-Path -Parent $Msi
$Repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot "..\..\..")).Path
$InstallDir = Join-Path $env:ProgramFiles "Freefall"
$BinDir = Join-Path $InstallDir "bin"
$Shortcut = Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\Freefall.lnk"
$ConsoleShortcut = Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\Freefall (command line).lnk"
$DesktopShortcut = Join-Path ([Environment]::GetFolderPath("CommonDesktopDirectory")) "Freefall.lnk"
$UninstallKeys = @(
  "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*",
  "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*"
)

function Get-AppsEntry {
  @(Get-ItemProperty -Path $UninstallKeys -ErrorAction SilentlyContinue |
    Where-Object { $_.PSObject.Properties["DisplayName"] -and $_.DisplayName -ceq "Freefall" })
}

function Get-MachinePathEntries {
  @(([Environment]::GetEnvironmentVariable("Path", "Machine") + "") -split ";" |
    ForEach-Object { $_.Trim().Trim('"').TrimEnd("\") } | Where-Object { $_ })
}

function Invoke-Msiexec([string[]] $Arguments, [switch] $AllowAbsent) {
  $p = Start-Process -FilePath "msiexec.exe" -ArgumentList $Arguments -Wait -PassThru
  # 3010: done, a restart is needed to finish; 1641: done, a restart was started.
  # An install that fails before registering this exact MSI has nothing to remove.
  if ($AllowAbsent -and $p.ExitCode -eq 1605) { return }
  if ($p.ExitCode -notin @(0, 3010, 1641)) { throw "msiexec $($Arguments -join ' ') exited with $($p.ExitCode)" }
}

if ((Get-AppsEntry) -or (Test-Path -LiteralPath $InstallDir) -or
    (Test-Path -LiteralPath $Shortcut) -or (Test-Path -LiteralPath $ConsoleShortcut) -or
    (Test-Path -LiteralPath $DesktopShortcut) -or ((Get-MachinePathEntries) -contains $BinDir)) {
  throw "this check needs a clean machine without a Freefall install, shortcut or PATH entry"
}

Write-Host "MSI SHA-256: $((Get-FileHash -Algorithm SHA256 -LiteralPath $Msi).Hash)"
$InstallFailure = $null
$RemoveFailure = $null
$Installed = $false
try {
  Write-Host "install"
  Invoke-Msiexec @("/i", "`"$Msi`"", "/qn", "/norestart", "/l*v", "`"$(Join-Path $Logs 'install.log')`"")
  $Installed = $true

  $Entry = @(Get-AppsEntry)
  if ($Entry.Count -ne 1) { throw "Apps and features: expected one Freefall entry, found $($Entry.Count)" }
  $Entry = $Entry[0]
  if ($Entry.DisplayVersion -ne $Version) { throw "Apps and features: version $($Entry.DisplayVersion), expected $Version" }
  if ($Entry.Publisher -ne "Freefall") { throw "Apps and features: publisher '$($Entry.Publisher)'" }
  if (-not ($Entry.UninstallString -match "MsiExec\.exe")) { throw "Apps and features: no uninstall command ($($Entry.UninstallString))" }
  Write-Host "Apps and features: $($Entry.DisplayName) $($Entry.DisplayVersion)"

  foreach ($f in @("freefall.cmd", "freefall-brain.cmd", "bin\freefall.exe", "bin\freefall-app.exe", "bin\freefall-brain.exe", "bin\freefall-windows.exe", "brain\python\python.exe", "LICENSE.txt")) {
    if (-not (Test-Path -LiteralPath (Join-Path $InstallDir $f))) { throw "missing after install: $f" }
  }
  $InstalledAppBytes = [IO.File]::ReadAllBytes((Join-Path $InstallDir "bin\freefall-app.exe"))
  $InstalledAppText = [Text.Encoding]::ASCII.GetString($InstalledAppBytes)
  if ($InstalledAppText -match 'level="requireAdministrator"') {
    throw "installed bin\freefall-app.exe must not request requireAdministrator"
  }
  if ($InstalledAppText -notmatch 'requestedExecutionLevel' -or $InstalledAppText -notmatch 'level="asInvoker"') {
    throw "installed bin\freefall-app.exe is missing its embedded asInvoker UAC manifest"
  }
  Write-Host "UAC manifest: bin\freefall-app.exe requests asInvoker"

  # What a user types in a new CMD window finds both commands on PATH (public
  # #1105: freefall-brain.cmd was only in the install folder, not on PATH). A new
  # terminal reads PATH from the registry; this process still has the old one.
  # The installer adds bin\ to the machine PATH (System="yes"), and the
  # uninstall takes it away again (public #1131).
  if ((Get-MachinePathEntries) -notcontains $BinDir) { throw "machine PATH is missing $BinDir" }
  # cmd.exe and where.exe look in the current folder before PATH: run from one
  # with no launcher in it, so only the installed copy can answer (public #1131).
  $OldPath = $env:Path
  Push-Location -LiteralPath $env:TEMP
  try {
    $env:Path = [Environment]::GetEnvironmentVariable("Path", "Machine") + ";" + [Environment]::GetEnvironmentVariable("Path", "User")
    foreach ($Name in @("freefall.exe", "freefall-brain.exe", "freefall-windows.exe")) {
      $Found = @(& where.exe $Name 2>$null)
      if ($LASTEXITCODE -ne 0 -or -not $Found) { throw "$Name is not on PATH after install" }
      $Want = Join-Path $BinDir $Name
      if ($Found[0].Trim() -ne $Want) { throw "$Name resolves to '$($Found[0])', expected '$Want'" }
      Write-Host "on PATH: $Name -> $($Found[0])"
    }
    # By name, through the bin\ binary launcher (#2555), to the brain CLI: it answers --help.
    $Help = & freefall-brain.exe --help | Out-String
    if ($LASTEXITCODE -ne 0 -or $Help -notmatch "usage") { throw "freefall-brain.exe --help by name failed: $Help" }
    Write-Host "freefall-brain.exe by name: returns help"
  } finally {
    $env:Path = $OldPath
    Pop-Location
  }
  # The launchers keep CRLF line ends (cmd can miss a goto label in LF-only files).
  foreach ($CmdName in @("freefall.cmd", "freefall-brain.cmd")) {
    $Launcher = [IO.File]::ReadAllText((Join-Path $InstallDir $CmdName))
    if ($Launcher -match "(?:^|[^\r])`n") { throw "$CmdName was installed with LF-only line ends" }
  }

  foreach ($Pair in @(@($Shortcut, "bin\freefall-app.exe"), @($ConsoleShortcut, "freefall.cmd"), @($DesktopShortcut, "bin\freefall-app.exe"))) {
    if (-not (Test-Path -LiteralPath $Pair[0])) { throw "no shortcut at $($Pair[0])" }
    $Link = (New-Object -ComObject WScript.Shell).CreateShortcut($Pair[0])
    $Want = Join-Path $InstallDir $Pair[1]
    if ($Link.TargetPath -ne $Want) { throw "the shortcut $($Pair[0]) points at '$($Link.TargetPath)', expected '$Want'" }
    Write-Host "Shortcut: $($Pair[0]) -> $($Link.TargetPath)"
  }

  $Python = Join-Path $InstallDir "brain\python\python.exe"
  & $Python -I -B -c "import freefall.cli, pywintypes, win32api, win32con, win32job, mcp.os.win32.utilities; print('installed brain imports')"
  if ($LASTEXITCODE -ne 0) { throw "the installed brain does not import" }
  & $Python -I -B -c "import onnxruntime, onnx_asr, numpy; from freefall.audio import local_speech; assert local_speech.runtime_available(); print('installed local-stt ok', onnxruntime.__version__)"
  if ($LASTEXITCODE -ne 0) { throw "installed local-stt speech engine does not import" }

  $SmokeScript = Join-Path $Repo "scripts\ci\check_installed_brain.py"
  if (-not (Test-Path -LiteralPath $SmokeScript)) { throw "missing MSI handshake script: $SmokeScript" }
  & $Python -I -B $SmokeScript $InstallDir
  if ($LASTEXITCODE -ne 0) { throw "the installed brain/client readiness check failed" }
} catch {
  $InstallFailure = $_
} finally {
  try {
    Write-Host "uninstall"
    Invoke-Msiexec @("/x", "`"$Msi`"", "/qn", "/norestart", "/l*v", "`"$(Join-Path $Logs 'uninstall.log')`"") -AllowAbsent:(-not $Installed)
    if (Get-AppsEntry) { throw "Apps and features still lists Freefall after uninstall" }
    foreach ($Link in @($Shortcut, $ConsoleShortcut, $DesktopShortcut)) {
      if (Test-Path -LiteralPath $Link) { throw "the shortcut is still there after uninstall: $Link" }
    }
    if (Test-Path -LiteralPath $InstallDir) { throw "$InstallDir is still there after uninstall" }
    if ((Get-MachinePathEntries) -contains $BinDir) { throw "machine PATH still has $BinDir after uninstall" }
  } catch {
    $RemoveFailure = $_
  }
}
if ($InstallFailure -and $RemoveFailure) {
  throw "install check failed: $($InstallFailure.Exception.Message); cleanup also failed: $($RemoveFailure.Exception.Message)"
}
if ($InstallFailure) { throw $InstallFailure }
if ($RemoveFailure) { throw $RemoveFailure }
Write-Host "install check: PASS"
