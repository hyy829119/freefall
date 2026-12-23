"""What a Windows user sees after installing the MSI (public #920, #925).

The v0.2.0 MSI had no setup screens and no Start menu entry: it copied files
to Program Files and added bin\\ to PATH, so to a new user it looked like
nothing happened. The installer now shows the license, its progress and a
last page that names the install folder; a Start menu entry starts the brain
and asks for tasks through a cmd launcher (no new program); and Apps and
features lists Freefall. The CI and release msi jobs install the built MSI,
check all of that and remove it (check-msi.ps1). These tests read the files;
the MSI is built and installed on Windows in CI.
"""

import io
import json
import os
import re
import socket
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
PKG = ROOT / "clients/windows/packaging"
WXS_TEXT = (PKG / "Freefall.wxs").read_text(encoding="utf-8")
SCRIPT = (PKG / "build-msi.ps1").read_text(encoding="utf-8")
START = (PKG / "freefall.cmd").read_text(encoding="utf-8")
CHECK = (PKG / "check-msi.ps1").read_text(encoding="utf-8")
WORKFLOWS = {
    name: (ROOT / ".github/workflows" / name).read_text(encoding="utf-8") for name in ("ci.yml", "release.yml")
}
W = "{http://wixtoolset.org/schemas/v4/wxs}"
UI = "{http://wixtoolset.org/schemas/v4/wxs/ui}"


def wxs() -> ET.Element:
    return ET.fromstring(WXS_TEXT)


def test_the_package_keeps_its_identity():
    pkg = wxs().find(f"{W}Package")
    # The same upgrade code, so a new MSI upgrades the v0.2.0 one in place.
    assert pkg.get("UpgradeCode") == "8CE23E8A-4ACA-422D-93C7-FC73103F1D20"
    assert pkg.get("Scope") == "perMachine" and pkg.get("Name") == pkg.get("Manufacturer") == "Freefall"
    assert pkg.find(f"{W}MajorUpgrade") is not None


def test_start_menu_entries_open_the_app_and_the_launcher():
    pkg = wxs().find(f"{W}Package")
    menu = [d for d in pkg.findall(f"{W}StandardDirectory") if d.get("Id") == "ProgramMenuFolder"]
    assert len(menu) == 1
    (comp,) = menu[0].findall(f"{W}Component")
    links = {link.get("Name"): link for link in comp.findall(f"{W}Shortcut")}
    assert links["Freefall"].get("Target") == "[INSTALLFOLDER]bin\\freefall-app.exe"
    assert links["Freefall (command line)"].get("Target") == "[INSTALLFOLDER]freefall.cmd"
    assert all(link.get("WorkingDirectory") == "INSTALLFOLDER" for link in links.values())
    key = comp.find(f"{W}RegistryValue")
    assert key.get("KeyPath") == "yes" and key.get("Root") == "HKCU"  # ICE43
    feature = pkg.find(f"{W}Feature")
    assert comp.get("Id") in {r.get("Id") for r in feature.findall(f"{W}ComponentRef")}


def test_desktop_shortcut_opens_the_app():
    pkg = wxs().find(f"{W}Package")
    desktop = [d for d in pkg.findall(f"{W}StandardDirectory") if d.get("Id") == "DesktopFolder"]
    assert len(desktop) == 1
    (comp,) = desktop[0].findall(f"{W}Component")
    (link,) = comp.findall(f"{W}Shortcut")
    assert link.get("Name") == "Freefall"
    assert link.get("Target") == "[INSTALLFOLDER]bin\\freefall-app.exe"
    assert link.get("WorkingDirectory") == "INSTALLFOLDER"
    assert link.get("Icon") == "FreefallIcon"
    key = comp.find(f"{W}RegistryValue")
    assert key.get("KeyPath") == "yes" and key.get("Root") == "HKCU"  # ICE43
    feature = pkg.find(f"{W}Feature")
    assert comp.get("Id") in {r.get("Id") for r in feature.findall(f"{W}ComponentRef")}


def test_the_installer_has_pages_and_says_where_freefall_went():
    pkg = wxs().find(f"{W}Package")
    wix_ui = pkg.find(f"{UI}WixUI")
    assert wix_ui.get("Id") == "WixUI_InstallDir"
    assert wix_ui.get("InstallDirectory") == "INSTALLFOLDER"
    # Default install folder stays Program Files\Freefall; InstallDirDlg lets users change it (#2357).
    pf = [d for d in pkg.findall(f"{W}StandardDirectory") if d.get("Id") == "ProgramFiles64Folder"]
    assert len(pf) == 1
    (install_dir,) = pf[0].findall(f"{W}Directory")
    assert install_dir.get("Id") == "INSTALLFOLDER" and install_dir.get("Name") == "Freefall"
    rtf = [v for v in pkg.findall(f"{W}WixVariable") if v.get("Id") == "WixUILicenseRtf"]
    assert rtf and rtf[0].get("Value") == "$(var.LicenseRtf)"
    (last,) = [p for p in pkg.findall(f"{W}SetProperty") if p.get("Id") == "WIXUI_EXITDIALOGOPTIONALTEXT"]
    # Set at run time in the UI sequence, so [INSTALLFOLDER] is the real folder.
    assert last.get("Sequence") == "ui" and last.get("After") == "CostFinalize"
    assert "[INSTALLFOLDER]" in last.get("Value") and "Start menu" in last.get("Value")
    assert len(last.get("Value")) <= 120, "the last page has room for about three short lines"


def test_apps_and_features_lists_it_with_links_and_no_modify():
    pkg = wxs().find(f"{W}Package")
    props = {p.get("Id"): p.get("Value") for p in pkg.findall(f"{W}Property")}
    assert props["ARPURLINFOABOUT"].startswith("https://github.com/")
    assert props["ARPHELPLINK"].startswith("https://github.com/")
    # No Modify button: WixUI_InstallDir sets ARPNOMODIFY=1 (and so must not be
    # set here, see below); check-msi.ps1 sees the result on Windows.
    assert pkg.find(f"{UI}WixUI").get("Id") == "WixUI_InstallDir"
    assert "ARPNOMODIFY" in WIXUI_INSTALLDIR_502["Property"]


# What <ui:WixUI Id="WixUI_InstallDir" InstallDirectory="INSTALLFOLDER"/> links
# in from the WiX 5.0.2 UI extension (wixtoolset/wix tag v5.0.2,
# src/ext/UI/wixlib: WixUI_InstallDir.wxs, Common.wxs, Common_Platform.wxi for
# x64, UICompiler.cs emitting WIXUI_INSTALLDIR, and the dialogs they reference).
# A symbol defined both there and in Freefall.wxs fails the link: public msi
# job on 3008523, "WIX0091: Duplicate Property with identifier ARPNOMODIFY".
# Update when build-msi.ps1 moves to another WiX version.
WIXUI_VERSION = "5.0.2"
WIXUI_INSTALLDIR_502 = {
    "Property": {
        "ARPNOMODIFY",
        "BURNMSIMODIFY",
        "BURNMSIREPAIR",
        "BURNMSIUNINSTALL",
        "DefaultUIFont",
        "ErrorDialog",
        "WIXUI_INSTALLDIR",
        "WixUIRMOption",
    },
    "Dialog": {
        "BrowseDlg",
        "CancelDlg",
        "DiskCostDlg",
        "ErrorDlg",
        "ExitDialog",
        "FatalError",
        "FilesInUse",
        "InstallDirDlg",
        "InvalidDirDlg",
        "LicenseAgreementDlg",
        "MaintenanceTypeDlg",
        "MaintenanceWelcomeDlg",
        "MsiRMFilesInUse",
        "OutOfDiskDlg",
        "OutOfRbDiskDlg",
        "PrepareDlg",
        "ProgressDlg",
        "ResumeDlg",
        "UserExit",
        "VerifyReadyDlg",
        "WaitForCostingDlg",
        "WelcomeDlg",
    },
    "TextStyle": {"WixUI_Font_Bigger", "WixUI_Font_Normal", "WixUI_Font_Title"},
    "Binary": {
        "WixUI_Bmp_Banner",
        "WixUI_Bmp_Dialog",
        "WixUI_Bmp_New",
        "WixUI_Bmp_Up",
        "WixUI_Ico_Exclam",
        "WixUI_Ico_Info",
        "WixUiCa_X64",
    },
    "CustomAction": {"WixUIPrintEula_X64", "WixUIValidatePath_X64"},
    "UI": {"WixUI_Common", "WixUI_InstallDir", "WixUI_InstallDir_X64"},
}


def test_freefall_wxs_defines_nothing_wixui_installdir_defines():
    assert f'[string] $WixVersion = "{WIXUI_VERSION}"' in SCRIPT, "re-read the UI wixlib for the new WiX"
    ours = {kind: set() for kind in WIXUI_INSTALLDIR_502}
    for el in wxs().iter():
        kind = el.tag.removeprefix(W)
        if kind in ours and el.get("Id"):
            ours[kind].add(el.get("Id").split()[-1])
    # SetProperty is a custom action named Set<Id>; the property it sets is not defined.
    clashes = {kind: ours[kind] & WIXUI_INSTALLDIR_502[kind] for kind in ours}
    assert not any(clashes.values()), clashes
    assert ours["Property"] == {"ARPURLINFOABOUT", "ARPHELPLINK", "ARPPRODUCTICON"}, "the check sees our properties"


def test_the_build_pins_the_ui_extension_and_passes_the_license():
    assert '$UiExt = "WixToolset.UI.wixext/$WixVersion"' in SCRIPT
    assert "& $Wix extension add $UiExt" in SCRIPT and "-ext $UiExt" in SCRIPT
    assert '-d "LicenseRtf=$LicenseRtf"' in SCRIPT
    assert "{\\rtf1\\ansi" in SCRIPT and ".Replace('{', '\\{').Replace('}', '\\}')" in SCRIPT


def test_no_new_program_ships_for_the_start_menu():
    # The only program the build copies in is the client; cmd.exe runs the launchers.
    copied = re.findall(r"Copy-Item -LiteralPath \(Join-Path [^)]*\"([^\"]+\.exe)\"\)", SCRIPT)
    assert copied == ["clients\\target\\release\\freefall-windows.exe"]
    assert 'foreach ($Launcher in @("freefall.cmd", "freefall-brain.cmd", "bin\\freefall-brain.cmd"))' in SCRIPT
    assert '($Text -replace "`r?`n", "`r`n")' in SCRIPT, "launchers are written with CRLF"


def test_freefall_brain_cmd_works_by_name_from_path():
    """Public #1105: in a new CMD window, `freefall-brain.cmd` was "not
    recognized". The installer puts only bin\\ on PATH, and the brain launcher
    sits one folder up. bin\\freefall-brain.cmd runs it, and the install check
    finds both commands on the new PATH and starts the brain by name."""
    paths = [e.get("Value") for e in wxs().iter(f"{W}Environment") if e.get("Name") == "PATH"]
    assert paths == ["[INSTALLFOLDER]bin"], "PATH gets bin\\ and nothing else"
    shim = (PKG / "bin" / "freefall-brain.cmd").read_text(encoding="utf-8")
    assert shim.isascii()
    code = [ln.strip() for ln in shim.splitlines() if ln.strip() and not ln.strip().lower().startswith("rem")]
    # The real launcher, one folder up, with every argument (--port and the like).
    assert code == ["@echo off", '"%~dp0..\\freefall-brain.cmd" %*']
    brain = (PKG / "freefall-brain.cmd").read_text(encoding="utf-8")
    assert '"%~dp0brain\\python\\python.exe" -I -B -m' in brain, (
        "resolves from its own folder, wherever it is called from"
    )
    for needle in (
        '"bin\\freefall-brain.cmd"',
        '[Environment]::GetEnvironmentVariable("Path", "Machine")',
        "& where.exe $Name",
        '@("freefall-brain.cmd", "freefall-windows.exe")',
        'cmd.exe /d /c "freefall-brain.cmd --help"',
        "$env:Path = $OldPath",
    ):
        assert needle in CHECK, needle


def test_the_launcher_starts_the_brain_once_and_runs_tasks_in_dry_run():
    assert START.isascii()
    lines = [ln.strip() for ln in START.splitlines() if not ln.strip().lower().startswith(("rem", "echo"))]
    body = "\n".join(lines)
    # Start the brain only when no brain answers the connection check. The
    # check runs on fake backends: no input hooks, no screen frame, and no
    # sharing notice the user would never see (output goes to nul).
    assert '"%CLIENT%" --fake >nul 2>&1\nset "CODE=%errorlevel%"\nif "%CODE%"=="0" goto ready' in body
    assert '"%CLIENT%" --fake >nul 2>&1 && goto ready' in body
    # Smart App Control / WDAC block codes get a clear explanation (#1826).
    for sac_code in ("1073751882", "-1073740760", "4551"):
        assert f'if "%CODE%"=="{sac_code}" goto smart_app_control' in body, sac_code
    assert "Smart App Control" in START and "CodeIntegrity" in START
    probes = re.findall(r'"%CLIENT%"[^\n]*>nul', body)
    assert len(probes) == 2 and all("--fake" in p for p in probes), probes
    # Says plainly, before anything, that the Windows preview does not act yet.
    notice = START.index("It does not click or type yet.")
    assert notice < START.index('"%CLIENT%"') and "plans each task and shows what it would do" in START
    assert 'start "Freefall brain" /min "%HERE%freefall-brain.cmd"' in body
    # Prompt loop runs through the bundled isolated Python so real console
    # lines over 1023 characters are never split by cmd.exe `set /p` (#1292/#1326/#1066).
    assert 'set "PYTHON=%HERE%brain\\python\\python.exe"' in body
    assert '"%PYTHON%" -I -B -X utf8 -m freefall.windows_launcher "%CLIENT%"' in body
    assert "set /p" not in body.lower()
    # Port 8765 bind check runs before launching a second brain (#1869).
    assert 'if "%HELD%"=="0" goto port_taken' in body
    assert "--mode" not in body, "the Start menu entry runs in the client's default mode, dry-run"
    # Public #1826: explain Smart App Control / Code Integrity blocks instead of suggesting reinstall.
    for code in ("1073751882", "-1073740760", "4551"):
        assert f'if "%CODE%"=="{code}" goto smart_app_control' in body
    assert "Smart App Control" in START and "CodeIntegrity" in START and "3077" in START
    assert "Reinstalling Freefall will not" in START


_FAKE_CLIENT = (
    "@echo off\r\n"
    "setlocal EnableExtensions\r\n"
    'set "N=0"\r\n'
    'if exist "%~dp0count.txt" set /p N=<"%~dp0count.txt"\r\n'
    "set /a N+=1\r\n"
    '>"%~dp0count.txt" echo %N%\r\n'
    'set "CODE=1"\r\n'
    'if exist "%~dp0default.txt" set /p CODE=<"%~dp0default.txt"\r\n'
    'if exist "%~dp0code%N%.txt" set /p CODE=<"%~dp0code%N%.txt"\r\n'
    "exit /b %CODE%\r\n"
)


def test_windows_launcher_prompt_loop_offline():
    from freefall import windows_launcher

    assert windows_launcher.build_argv("client.exe", "hello") == ["client.exe", "--text", "hello"]
    assert "--mode" not in windows_launcher.build_argv("client.exe", "hello")

    seen: list[list[str]] = []
    lines = [
        "",
        "   ",
        "\t",
        " \t ",
        "A" * 1023,
        "B" * 1024,
        "C" * 1120,
        "D" * 2500,
        r'open "C:\My Folder\"',
        "Hello! World! 100% %PATH%",
        r"open (C:\Temp\a)",
        "a\tb\\",
        " \ta\tb\\",
        ";hello",
        "NEXT",
    ]
    stdin = io.StringIO("\r\n".join(lines) + "\r\n")
    stdout = io.StringIO()
    stderr = io.StringIO()
    rc = windows_launcher.prompt_loop(
        r"C:\Program Files\Freefall\bin\freefall-windows.exe",
        stdin=stdin,
        stdout=stdout,
        stderr=stderr,
        runner=lambda argv: (seen.append(argv), 0)[1],
    )
    assert rc == 0 and stderr.getvalue() == ""
    assert [argv[1:] for argv in seen] == [
        ["--text", "A" * 1023],
        ["--text", "B" * 1024],
        ["--text", "C" * 1120],
        ["--text", "D" * 2500],
        ["--text", r'open "C:\My Folder\"'],
        ["--text", "Hello! World! 100% %PATH%"],
        ["--text", r"open (C:\Temp\a)"],
        ["--text", "a\tb\\"],
        ["--text", " \ta\tb\\"],
        ["--text", ";hello"],
        ["--text", "NEXT"],
    ]

    # OS process errors (e.g. >32K line or NUL byte) report once without splitting or exiting.
    err_out = io.StringIO()
    calls = []

    def fail_first(argv: list[str]) -> int:
        calls.append(argv[2])
        if len(calls) == 1:
            raise OSError("command line too long")
        return 0

    rc2 = windows_launcher.prompt_loop(
        "client.exe",
        stdin=io.StringIO("too_long\nNEXT\n"),
        stdout=io.StringIO(),
        stderr=err_out,
        runner=fail_first,
    )
    assert rc2 == 0 and calls == ["too_long", "NEXT"]
    assert "error: could not run task: command line too long" in err_out.getvalue()

    # Ctrl+C exits cleanly with 130.
    class InterruptStdin:
        def readline(self) -> str:
            raise KeyboardInterrupt

    assert windows_launcher.prompt_loop("client.exe", stdin=InterruptStdin(), stdout=io.StringIO()) == 130


@pytest.mark.skipif(sys.platform != "win32", reason="Windows CreateProcessW quoting is Windows-only")
def test_windows_launcher_preserves_quotes_backslashes_and_long_lines(tmp_path):
    """Real CreateProcessW -> CommandLineToArgvW round-trip via python.exe."""
    from freefall import windows_launcher

    out_file = tmp_path / "argv.json"
    rec = tmp_path / "rec.py"
    rec.write_text(
        "import json, os, pathlib, sys\n"
        "pathlib.Path(os.environ['FREEFALL_TEST_OUT']).write_text("
        "json.dumps(sys.argv[1:]), encoding='utf-8')\n",
        encoding="utf-8",
    )
    env_prev = os.environ.get("FREEFALL_TEST_OUT")
    os.environ["FREEFALL_TEST_OUT"] = str(out_file)
    try:
        cases = [
            "A" * 1023,
            "B" * 1024,
            "C" * 1120,
            "D" * 2500,
            r"open C:" + "\\",
            r'open "C:\Windows\Temp\"',
            r"open C:\a" + "\\\\",
            r"open C:\a" + "\\\\\\",
            "\\",
            "\\\\",
            "a\tb\\",
            " \ta\tb\\",
            ";hello",
            "Hello! World! 100% %PATH%",
            r"open (C:\Temp\a)",
            "set a=1 & echo b | findstr ^c <in >out",
            r"a&b|c<d>e^f(g)h%PATH%!TEMP!=1*2?3" + "\\",
            "caf\u00e9 \u4e2d\u6587 \U0001f600",
        ]
        for task in cases:
            out_file.unlink(missing_ok=True)
            argv = [sys.executable, "-I", "-B", "-X", "utf8", str(rec), *windows_launcher.build_argv("x", task)[1:]]
            assert windows_launcher._run_client(argv, inherit_stdin=False) == 0
            assert json.loads(out_file.read_text(encoding="utf-8")) == ["--text", task], task[:40]
    finally:
        if env_prev is None:
            os.environ.pop("FREEFALL_TEST_OUT", None)
        else:
            os.environ["FREEFALL_TEST_OUT"] = env_prev


def _run_in_conpty(cmdline: str, inputs: list[str], cwd: str, env: dict[str, str]) -> int:
    import ctypes
    import ctypes.wintypes as w
    import threading
    import time

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

    class COORD(ctypes.Structure):
        _fields_ = [("X", w.SHORT), ("Y", w.SHORT)]

    class STARTUPINFOEXW(ctypes.Structure):
        _fields_ = [
            ("cb", w.DWORD),
            ("lpReserved", w.LPWSTR),
            ("lpDesktop", w.LPWSTR),
            ("lpTitle", w.LPWSTR),
            ("dwX", w.DWORD),
            ("dwY", w.DWORD),
            ("dwXSize", w.DWORD),
            ("dwYSize", w.DWORD),
            ("dwXCountChars", w.DWORD),
            ("dwYCountChars", w.DWORD),
            ("dwFillAttribute", w.DWORD),
            ("dwFlags", w.DWORD),
            ("wShowWindow", w.WORD),
            ("cbReserved2", w.WORD),
            ("lpReserved2", ctypes.POINTER(w.BYTE)),
            ("hStdInput", w.HANDLE),
            ("hStdOutput", w.HANDLE),
            ("hStdError", w.HANDLE),
            ("lpAttributeList", ctypes.c_void_p),
        ]

    class PROCESS_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("hProcess", w.HANDLE),
            ("hThread", w.HANDLE),
            ("dwProcessId", w.DWORD),
            ("dwThreadId", w.DWORD),
        ]

    kernel32.CreatePipe.argtypes = [ctypes.POINTER(w.HANDLE), ctypes.POINTER(w.HANDLE), ctypes.c_void_p, w.DWORD]
    kernel32.CreatePseudoConsole.argtypes = [COORD, w.HANDLE, w.HANDLE, w.DWORD, ctypes.POINTER(w.HANDLE)]
    kernel32.CreatePseudoConsole.restype = ctypes.c_long
    kernel32.ClosePseudoConsole.argtypes = [w.HANDLE]
    kernel32.InitializeProcThreadAttributeList.argtypes = [
        ctypes.c_void_p,
        w.DWORD,
        w.DWORD,
        ctypes.POINTER(ctypes.c_size_t),
    ]
    kernel32.UpdateProcThreadAttribute.argtypes = [
        ctypes.c_void_p,
        w.DWORD,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]
    kernel32.DeleteProcThreadAttributeList.argtypes = [ctypes.c_void_p]
    kernel32.CreateProcessW.argtypes = [
        w.LPCWSTR,
        w.LPWSTR,
        ctypes.c_void_p,
        ctypes.c_void_p,
        w.BOOL,
        w.DWORD,
        ctypes.c_void_p,
        w.LPCWSTR,
        ctypes.c_void_p,
        ctypes.POINTER(PROCESS_INFORMATION),
    ]
    kernel32.WaitForSingleObject.argtypes = [w.HANDLE, w.DWORD]
    kernel32.GetExitCodeProcess.argtypes = [w.HANDLE, ctypes.POINTER(w.DWORD)]
    kernel32.CloseHandle.argtypes = [w.HANDLE]
    kernel32.WriteFile.argtypes = [w.HANDLE, ctypes.c_void_p, w.DWORD, ctypes.POINTER(w.DWORD), ctypes.c_void_p]
    kernel32.ReadFile.argtypes = [w.HANDLE, ctypes.c_void_p, w.DWORD, ctypes.POINTER(w.DWORD), ctypes.c_void_p]

    in_r, in_w = w.HANDLE(), w.HANDLE()
    out_r, out_w = w.HANDLE(), w.HANDLE()
    assert kernel32.CreatePipe(ctypes.byref(in_r), ctypes.byref(in_w), None, 0)
    assert kernel32.CreatePipe(ctypes.byref(out_r), ctypes.byref(out_w), None, 0)
    hpc = w.HANDLE()
    assert kernel32.CreatePseudoConsole(COORD(120, 30), in_r, out_w, 0, ctypes.byref(hpc)) == 0
    kernel32.CloseHandle(in_r)
    kernel32.CloseHandle(out_w)

    size = ctypes.c_size_t(0)
    kernel32.InitializeProcThreadAttributeList(None, 1, 0, ctypes.byref(size))
    attr_buf = ctypes.create_string_buffer(size.value)
    assert kernel32.InitializeProcThreadAttributeList(attr_buf, 1, 0, ctypes.byref(size))
    assert kernel32.UpdateProcThreadAttribute(attr_buf, 0, 0x00020016, hpc, ctypes.sizeof(w.HANDLE), None, None)

    env_block = "\0".join(f"{k}={v}" for k, v in env.items()) + "\0\0"
    env_buf = ctypes.create_unicode_buffer(env_block)

    si = STARTUPINFOEXW()
    si.cb = ctypes.sizeof(STARTUPINFOEXW)
    si.dwFlags = 0x00000100  # STARTF_USESTDHANDLES: attach ConPTY instead of parent pipes
    si.lpAttributeList = ctypes.addressof(attr_buf)
    pi = PROCESS_INFORMATION()
    cmd_buf = ctypes.create_unicode_buffer(cmdline)
    ok = kernel32.CreateProcessW(
        None,
        cmd_buf,
        None,
        None,
        False,
        0x00080000 | 0x00000400,  # EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT
        ctypes.addressof(env_buf),
        cwd,
        ctypes.byref(si),
        ctypes.byref(pi),
    )
    assert ok, f"CreateProcessW failed: {ctypes.get_last_error()}"

    ansi = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
    cond = threading.Condition()
    seen_text = [""]

    def drain() -> None:
        buf = ctypes.create_string_buffer(4096)
        read = w.DWORD()
        while kernel32.ReadFile(out_r, buf, 4096, ctypes.byref(read), None) and read.value > 0:
            chunk = buf.raw[: read.value].decode("utf-8", errors="replace")
            with cond:
                seen_text[0] += chunk
                cond.notify_all()

    t = threading.Thread(target=drain, daemon=True)
    t.start()

    def wait_for_prompts(count: int, timeout: float = 10.0) -> None:
        deadline = time.monotonic() + timeout
        with cond:
            while ansi.sub("", seen_text[0]).count("What should Freefall do?") < count:
                remaining = deadline - time.monotonic()
                assert remaining > 0, f"timed out waiting for prompt #{count}; output={seen_text[0][-300:]!r}"
                cond.wait(remaining)

    try:
        for idx, line in enumerate(inputs, 1):
            wait_for_prompts(idx)
            data = (line + "\r").encode("utf-8")
            for i in range(0, len(data), 256):
                chunk = data[i : i + 256]
                written = w.DWORD()
                kernel32.WriteFile(in_w, chunk, len(chunk), ctypes.byref(written), None)
                time.sleep(0.002)
        assert kernel32.WaitForSingleObject(pi.hProcess, 15000) == 0
        exit_code = w.DWORD()
        assert kernel32.GetExitCodeProcess(pi.hProcess, ctypes.byref(exit_code))
        return int(exit_code.value)
    finally:
        kernel32.ClosePseudoConsole(hpc)
        kernel32.CloseHandle(in_w)
        kernel32.CloseHandle(out_r)
        kernel32.DeleteProcThreadAttributeList(attr_buf)
        kernel32.CloseHandle(pi.hThread)
        kernel32.CloseHandle(pi.hProcess)
        t.join(timeout=2.0)


@pytest.mark.skipif(sys.platform != "win32", reason="cmd.exe and ConPTY are Windows-only")
def test_freefall_cmd_reads_long_console_lines_without_splitting(tmp_path):
    """Public #1292: under a real Windows console (GetConsoleMode succeeds),
    freefall.cmd passes 1023-, 1024-, 1120-, and 2500-character lines each as
    one complete `--text` task instead of splitting at 1023 characters."""
    install = tmp_path / "Program Files" / "Freefall"
    (install / "bin").mkdir(parents=True)
    out_file = tmp_path / "calls.jsonl"
    rec = tmp_path / "record.py"
    rec.write_text(
        "import ctypes, json, os, pathlib, sys\n"
        "k32 = ctypes.windll.kernel32\n"
        "mode = ctypes.c_uint()\n"
        "is_con = bool(k32.GetConsoleMode(k32.GetStdHandle(-10), ctypes.byref(mode)))\n"
        "with pathlib.Path(os.environ['FREEFALL_TEST_OUT']).open('a', encoding='utf-8') as f:\n"
        "    f.write(json.dumps({'argv': sys.argv[1:], 'is_con': is_con}) + '\\n')\n",
        encoding="utf-8",
    )
    stub = install / "bin" / "stub.cmd"
    stub.write_bytes(
        (
            "@echo off\r\n"
            "setlocal DisableDelayedExpansion\r\n"
            'if "%~1"=="--fake" exit /b 0\r\n'
            '"%FREEFALL_TEST_PY%" -I -B -X utf8 "%FREEFALL_TEST_REC%" %*\r\n'
        ).encode("ascii")
    )
    # Stage freefall.cmd with CRLF like build-msi.ps1; only swap the client
    # binary and bundled python path for the test harness.
    patched = (
        START.replace(r"bin\freefall-windows.exe", r"bin\stub.cmd")
        .replace('"%CLIENT%" --fake', 'call "%CLIENT%" --fake')
        .replace(r'set "PYTHON=%HERE%brain\python\python.exe"', f'set "PYTHON={sys.executable}"')
    )
    launcher = install / "freefall.cmd"
    launcher.write_bytes(patched.replace("\r\n", "\n").replace("\n", "\r\n").encode("ascii"))

    env = os.environ.copy()
    env["FREEFALL_TEST_PY"] = sys.executable
    env["FREEFALL_TEST_REC"] = str(rec)
    env["FREEFALL_TEST_OUT"] = str(out_file)

    # 1. Real console (ConPTY, GetConsoleMode succeeds): 1023/1024/1120/2500 + blanks + NEXT + Ctrl+Z EOF.
    rc = _run_in_conpty(
        f'cmd.exe /d /c "{launcher}"',
        [
            "",
            "   ",
            " \t ",
            "A" * 1023,
            "B" * 1024,
            "C" * 1120,
            "D" * 2500,
            r"open C:\Windows\Temp" + "\\",
            "a\tb\\",
            "NEXT",
            "\x1a",
        ],
        str(install),
        env,
    )
    assert rc == 0
    rows = [json.loads(ln) for ln in out_file.read_text(encoding="utf-8").splitlines() if ln.strip()]
    assert rows and all(r["is_con"] for r in rows), "must run with a real Windows console handle"
    assert [r["argv"] for r in rows] == [
        ["--text", "A" * 1023],
        ["--text", "B" * 1024],
        ["--text", "C" * 1120],
        ["--text", "D" * 2500],
        ["--text", r"open C:\Windows\Temp" + "\\"],
        ["--text", "a\tb\\"],
        ["--text", "NEXT"],
    ]

    # 2. Redirected CRLF stdin through real cmd.exe (including 45 consecutive blank lines).
    out_file.unlink(missing_ok=True)
    inp_file = tmp_path / "in.txt"
    redirected = ["", "   ", "\t", " \t "] * 12 + ["B" * 1024, "C" * 1120, ";hello", "NEXT"]
    inp_file.write_bytes(("\r\n".join(redirected) + "\r\n").encode("utf-8"))
    with inp_file.open("rb") as fh:
        res = subprocess.run(
            ["cmd.exe", "/d", "/c", str(launcher)],
            stdin=fh,
            capture_output=True,
            text=True,
            errors="replace",
            env=env,
            timeout=15,
        )
    assert res.returncode == 0 and res.stderr == "", (res.returncode, res.stderr)
    redir_rows = [json.loads(ln) for ln in out_file.read_text(encoding="utf-8").splitlines() if ln.strip()]
    assert [r["argv"] for r in redir_rows] == [
        ["--text", "B" * 1024],
        ["--text", "C" * 1120],
        ["--text", ";hello"],
        ["--text", "NEXT"],
    ]


@pytest.mark.skipif(sys.platform != "win32", reason="runs the launcher in cmd.exe")
def test_the_launcher_stops_when_something_else_holds_the_brain_port(tmp_path):
    """Port 8765 held by another program stops immediately with a port message (#1869)."""
    check = (
        '"%MISSING%" -I -B -c "import errno, socket, sys; a = (\'127.0.0.1\', 8765); '
        "exec('try:\\n socket.socket().bind(a)\\nexcept OSError as e:\\n "
        "sys.exit(e.errno not in (errno.EADDRINUSE, errno.EACCES))'); sys.exit(1)\" >nul 2>&1"
    )
    assert START.count(check) == 1
    assert START.index(check) < START.index('start "Freefall brain"')
    script = START.replace(r"bin\freefall-windows.exe", r"bin\freefall-windows.cmd")
    script = script.replace('"%CLIENT%" --fake', 'call "%CLIENT%" --fake')
    script = script.replace('start "Freefall brain" /min "%HERE%', 'call "%HERE%')
    script = script.replace(
        '"%PYTHON%" -I -B -X utf8 -m freefall.windows_launcher "%CLIENT%"', "echo TASK-PROMPT& exit /b 0"
    )
    not_a_program = tmp_path / "not a program.exe"
    not_a_program.write_bytes(b"MZ")

    def run(codes, default, port, *, python=sys.executable):
        here = tmp_path / f"case {len(list(tmp_path.iterdir()))}" / "Free fall (x86) & co"
        (here / "bin").mkdir(parents=True)
        own = script.replace(check, check.replace('"%MISSING%"', f'"{python}"').replace("8765", str(port)))
        (here / "freefall.cmd").write_text(own, encoding="ascii")
        (here / "bin/freefall-windows.cmd").write_text(_FAKE_CLIENT, encoding="ascii")
        for i, code in enumerate(codes, 1):
            (here / f"bin/code{i}.txt").write_text(f"{code}\n", encoding="ascii")
        (here / "bin/default.txt").write_text(f"{default}\n", encoding="ascii")
        (here / "freefall-brain.cmd").write_text('@echo off\n>"%~dp0started.txt" echo started\n', encoding="ascii")
        (here / "brain/python").mkdir(parents=True)
        (here / "brain/python/python.exe").write_bytes(b"MZ")
        done = subprocess.run(
            ["cmd.exe", "/d", "/c", "call", str(here / "freefall.cmd")],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=120,
        )
        probes = int((here / "bin/count.txt").read_text().strip())
        return done.returncode, done.stdout, probes, (here / "started.txt").exists()

    with socket.socket() as held:
        held.bind(("127.0.0.1", 0))
        held.listen(16)
        port = held.getsockname()[1]
        code, out, probes, started = run([], 1, port)
        assert code == 1 and probes == 1 and not started, out
        assert "cannot start its brain: port 8765" in out and "findstr :8765" in out, out
        assert "within a minute" not in out and "Freefall is ready" not in out and "TASK-PROMPT" not in out
        code, out, probes, started = run([0], 1, port)
        assert code == 0 and probes == 1 and not started and "TASK-PROMPT" in out, out
        code, out, probes, started = run([1, 0], 1, port, python=not_a_program)
        assert code == 0 and probes == 2 and started and "Freefall is ready" in out, out
    with socket.socket() as wide:
        wide.bind(("0.0.0.0", 0))
        wide.listen(16)
        code, out, probes, started = run([1, 0], 1, wide.getsockname()[1])
        assert code == 0 and probes == 2 and started and "port 8765, the brain's port" not in out, out
    with socket.socket() as sole:
        sole.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        sole.bind(("0.0.0.0", 0))
        sole.listen(16)
        code, out, probes, started = run([], 1, sole.getsockname()[1])
        assert code == 1 and probes == 1 and not started and "cannot start its brain: port 8765" in out, out
    with socket.socket() as gone:
        gone.bind(("127.0.0.1", 0))
        port = gone.getsockname()[1]
    code, out, probes, started = run([1, 1, 0], 1, port)
    assert code == 0 and probes == 3 and started and "port 8765, the brain's port" not in out, out
    code, out, probes, started = run([], 1, port)
    assert code == 1 and probes == 61 and started and "within a minute" in out, out
    for sac_code in (1073751882, -1073740760, 4551):
        code, out, probes, started = run([sac_code], 1, port)
        assert code == 1 and probes == 1 and not started, out
        assert f"exit code {sac_code}" in out and "Smart App Control" in out and "CodeIntegrity" in out, out


def test_ci_and_release_install_check_and_remove_the_msi():
    for name, text in WORKFLOWS.items():
        job = re.search(r"(?ms)^  msi:\n(.*?)(?=^  [\w-]+:\n|\Z)", text).group(1)
        assert job.index("build-msi.ps1") < job.index("check-msi.ps1"), name
    for needle in (
        'DisplayName -ceq "Freefall"',
        "Start Menu\\Programs\\Freefall.lnk",
        "CommonDesktopDirectory",
        "freefall.cmd",
        "/qn",
        "/l*v",
        "-notin @(0, 3010, 1641)",
        "still lists Freefall after uninstall",
        "is still there after uninstall",
        "import freefall.cli, pywintypes, win32api, win32con, win32job, mcp.os.win32.utilities",
        "import onnxruntime, onnx_asr, numpy",
    ):
        assert needle in CHECK, needle


def test_only_what_the_brain_runs_is_shipped():
    for name in ('"setuptools"', '"_distutils_hack"', '"distutils-precedence.pth"', '"pythonwin"', '"win32comext"'):
        assert name in SCRIPT, name
    assert '$Win32Keep = @("win32api.pyd", "win32job.pyd", "_win32sysloader.pyd")' in SCRIPT
    # The build proves the pruned pywin32 still loads what mcp imports.
    assert "import pywintypes, win32api, win32con, win32job, mcp.os.win32.utilities" in SCRIPT
    prune = SCRIPT.index("$Win32Keep")
    assert prune < SCRIPT.index("import pywintypes, win32api") and prune < SCRIPT.index("-m compileall")


def test_mcp_needs_no_more_of_pywin32_than_is_kept():
    import mcp

    utilities = Path(mcp.__file__).parent / "os" / "win32" / "utilities.py"
    imported = set(re.findall(r"^\s*import (\w+)", utilities.read_text(encoding="utf-8"), re.M))
    pywin32 = {m for m in imported if m.startswith(("win32", "pywin", "pythoncom"))}
    assert pywin32 == {"pywintypes", "win32api", "win32con", "win32job"}


def test_the_lock_tool_reads_and_writes_utf8():
    # The Windows build runs check-lock and check-report, where the default
    # encoding is the ANSI code page.
    tool = (ROOT / "scripts/dmg_brain.py").read_text(encoding="utf-8")
    calls = re.findall(r"\.(?:read|write)_text\((.*)", tool)
    assert len(calls) >= 8
    for call in calls:
        assert 'encoding="utf-8"' in call, call


def test_gui_app_embeds_as_invoker_uac_manifest():
    manifest_path = PKG / "freefall-app.manifest"
    manifest_text = manifest_path.read_text(encoding="utf-8")
    root = ET.fromstring(manifest_text)
    v3 = "{urn:schemas-microsoft-com:asm.v3}"
    levels = [(el.get("level"), el.get("uiAccess")) for el in root.iter(f"{v3}requestedExecutionLevel")]
    assert levels == [("asInvoker", "false")]
    assert "requireAdministrator" not in manifest_text
    assert "PerMonitorV2" in manifest_text
    assert "freefall-app.manifest" in SCRIPT
    assert '"-outputresource:$StagedApp;#1"' in SCRIPT
    assert '"-inputresource:$StagedApp;#1"' in SCRIPT
    assert '$ExecLevel.level -cne "asInvoker"' in SCRIPT
    assert "freefall-windows.exe;#1" not in SCRIPT, "CLI stays asInvoker so launchers and tests work without Error 740"
    assert 'level="asInvoker"' in CHECK
    assert "must not request requireAdministrator" in CHECK
