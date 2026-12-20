"""Bring the target app back to the front before keyboard input (issue #236, #1834).

The CLI posts keys to whichever app has focus. To answer a terminal
confirmation the user brings the terminal forward (cmd-tab/alt-tab or a click),
so after the prompt an approved `type` or `press` would land in the terminal.
The brain records the app in front when a prompt opens and, before the next
keyboard line, activates it again and checks it is frontmost
(`bring_to_front`); if it cannot, the line is refused and nothing is typed.

macOS uses LaunchServices (`lsappinfo`) and AppKit (with `/usr/bin/open -b`
as fallback). Windows uses Win32 `GetForegroundWindow` / `SetForegroundWindow`
(`WinFrontApp`, public #1834) and tracks `(pid, hwnd)` so sibling windows in
the same process are never mixed up and a closed/hidden/reassigned target
window fails closed. Other platforms have no reader (`make_front_app` returns
None): no target is recorded and keyboard lines go to whichever app has focus,
as before.
"""

from __future__ import annotations

import ntpath
import re
import subprocess
import sys
import time
from typing import Any, Callable, Protocol

LSAPPINFO = "/usr/bin/lsappinfo"
OPEN = "/usr/bin/open"
# NSApplicationActivateIgnoringOtherApps
ACTIVATE_IGNORING_OTHER_APPS = 1 << 1
# How long the target app has to become frontmost after it is activated.
REFOCUS_TIMEOUT_S = 1.0
REFOCUS_POLL_S = 0.05
_PID = re.compile(r'"pid"\s*=\s*(\d+)')
# A bundle id as `open -b` takes it; anything else (NULL, an option-like
# string) is not passed on.
_BUNDLE = re.compile(r'"CFBundleIdentifier"\s*=\s*"([A-Za-z0-9][A-Za-z0-9.\-]*)"')
_NAME = re.compile(r'"LSDisplayName"\s*=\s*"(.*)"\s*$', re.M)


# Front target identity: process id on macOS (and simple fakes), `(pid, hwnd)`
# on Windows so refocusing never mixes up sibling windows of the same process.
FrontTarget = int | tuple[int, int]


def target_pid(target: FrontTarget) -> int:
    """Process id of a front target (`pid` or `(pid, hwnd)`)."""
    return target[0] if isinstance(target, tuple) else target


def read_front_target(front: FrontApp) -> FrontTarget | None:
    """Read the frontmost target: exact `(pid, hwnd)` when the backend supports
    `front_target()`, else `front_pid()`."""
    reader = getattr(front, "front_target", None)
    if callable(reader):
        return reader()
    return front.front_pid()


def _activate_target(front: FrontApp, target: FrontTarget) -> bool:
    activator = getattr(front, "activate_target", None)
    if callable(activator):
        return bool(activator(target))
    return front.activate(target_pid(target))


def _matches_target(front: FrontTarget | None, target: FrontTarget) -> bool:
    if front is None:
        return False
    if isinstance(target, tuple):
        return front == target
    return target_pid(front) == target


class FrontApp(Protocol):
    def front_pid(self) -> int | None:
        """The frontmost app's process id, None if it cannot be read."""

    def activate(self, pid: int) -> bool:
        """Ask for the app with this pid to come to the front."""

    def open_app(self, pid: int) -> bool:
        """Fallback: open the app with this pid by its bundle id."""

    def bundle_id(self, pid: int) -> str | None:
        """The app's bundle id, None if it cannot be read."""

    def app_name(self, pid: int) -> str | None:
        """The app's display name, None if it cannot be read."""


class MacFrontApp:
    def _run(self, *args: str) -> str:
        return subprocess.run([LSAPPINFO, *args], capture_output=True, text=True, timeout=2, check=False).stdout.strip()

    def front_pid(self) -> int | None:
        try:
            asn = self._run("front")
            if not asn:
                return None
            m = _PID.search(self._run("info", "-only", "pid", asn))
        except Exception:
            return None
        return int(m.group(1)) if m else None

    def activate(self, pid: int) -> bool:
        try:
            from AppKit import NSRunningApplication

            app = NSRunningApplication.runningApplicationWithProcessIdentifier_(pid)
            return bool(app is not None and app.activateWithOptions_(ACTIVATE_IGNORING_OTHER_APPS))
        except Exception:
            return False

    def bundle_id(self, pid: int) -> str | None:
        try:
            m = _BUNDLE.search(self._run("info", "-only", "bundleid", f"#{pid}"))
        except Exception:
            return None
        return m.group(1) if m else None

    def app_name(self, pid: int) -> str | None:
        """The display name for a prompt: control characters dropped, at
        most 60 characters."""
        try:
            m = _NAME.search(self._run("info", "-only", "name", f"#{pid}"))
        except Exception:
            return None
        if not m:
            return None
        name = "".join(ch for ch in m.group(1) if ch.isprintable())[:60].strip()
        return name or None

    def open_app(self, pid: int) -> bool:
        """`/usr/bin/open -b <bundle id>`: a fixed argv, no shell. If several
        instances share the bundle id, another may come forward; the caller
        reads the front app back by pid, so that fails closed."""
        bundle = self.bundle_id(pid)
        if bundle is None:
            return False
        try:
            done = subprocess.run([OPEN, "-b", bundle], capture_output=True, text=True, timeout=5, check=False)
        except Exception:
            return False
        return done.returncode == 0


def bring_to_front(
    front: FrontApp,
    target: FrontTarget,
    timeout_s: float = REFOCUS_TIMEOUT_S,
    poll_s: float = REFOCUS_POLL_S,
    sleep: Callable[[float], None] = time.sleep,
) -> str | None:
    """Bring `target` (`pid` on macOS, `(pid, hwnd)` on Windows) to the front
    and wait until it is frontmost. Returns how it got there ("already",
    "activate", "open") only once the frontmost target has been read back as
    `target`; None if it never was (activation declined or not obeyed, target
    window unavailable, and the `open -b` fallback did not bring it either)."""
    if _matches_target(read_front_target(front), target):
        return "already"

    def read_back() -> bool:
        for _ in range(max(1, round(timeout_s / poll_s))):
            sleep(poll_s)
            if _matches_target(read_front_target(front), target):
                return True
        return False

    if _activate_target(front, target) and read_back():
        return "activate"
    if front.open_app(target_pid(target)) and read_back():
        return "open"
    return None


_WIN_EXE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
_PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
_SW_RESTORE = 9


class _Win32Api:
    """Thin Win32 ctypes wrapper for WinFrontApp; constructed lazily on win32."""

    def __init__(self) -> None:
        import ctypes
        from ctypes import wintypes

        self._ctypes = ctypes
        self._wintypes = wintypes
        u = ctypes.WinDLL("user32", use_last_error=True)
        k = ctypes.WinDLL("kernel32", use_last_error=True)

        u.GetForegroundWindow.argtypes = []
        u.GetForegroundWindow.restype = wintypes.HWND
        u.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
        u.GetWindowThreadProcessId.restype = wintypes.DWORD
        u.IsWindow.argtypes = [wintypes.HWND]
        u.IsWindow.restype = wintypes.BOOL
        u.IsWindowVisible.argtypes = [wintypes.HWND]
        u.IsWindowVisible.restype = wintypes.BOOL
        u.IsIconic.argtypes = [wintypes.HWND]
        u.IsIconic.restype = wintypes.BOOL
        u.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
        u.ShowWindow.restype = wintypes.BOOL
        u.AllowSetForegroundWindow.argtypes = [wintypes.DWORD]
        u.AllowSetForegroundWindow.restype = wintypes.BOOL
        u.SetForegroundWindow.argtypes = [wintypes.HWND]
        u.SetForegroundWindow.restype = wintypes.BOOL
        u.BringWindowToTop.argtypes = [wintypes.HWND]
        u.BringWindowToTop.restype = wintypes.BOOL
        self._enum_cb = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
        u.EnumWindows.argtypes = [self._enum_cb, wintypes.LPARAM]
        u.EnumWindows.restype = wintypes.BOOL

        k.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        k.OpenProcess.restype = wintypes.HANDLE
        k.QueryFullProcessImageNameW.argtypes = [
            wintypes.HANDLE,
            wintypes.DWORD,
            wintypes.LPWSTR,
            ctypes.POINTER(wintypes.DWORD),
        ]
        k.QueryFullProcessImageNameW.restype = wintypes.BOOL
        k.CloseHandle.argtypes = [wintypes.HANDLE]
        k.CloseHandle.restype = wintypes.BOOL

        self._user32 = u
        self._kernel32 = k

    def foreground_hwnd(self) -> int:
        return int(self._user32.GetForegroundWindow() or 0)

    def window_pid(self, hwnd: int) -> int:
        pid = self._wintypes.DWORD(0)
        self._user32.GetWindowThreadProcessId(hwnd, self._ctypes.byref(pid))
        return int(pid.value)

    def is_window(self, hwnd: int) -> bool:
        return bool(self._user32.IsWindow(hwnd))

    def is_visible(self, hwnd: int) -> bool:
        return bool(self._user32.IsWindowVisible(hwnd))

    def is_iconic(self, hwnd: int) -> bool:
        return bool(self._user32.IsIconic(hwnd))

    def restore_window(self, hwnd: int) -> None:
        self._user32.ShowWindow(hwnd, _SW_RESTORE)

    def allow_foreground(self, pid: int) -> None:
        self._user32.AllowSetForegroundWindow(pid)

    def set_foreground(self, hwnd: int) -> bool:
        return bool(self._user32.SetForegroundWindow(hwnd))

    def bring_to_top(self, hwnd: int) -> None:
        self._user32.BringWindowToTop(hwnd)

    def visible_top_windows(self) -> list[tuple[int, int]]:
        found: list[tuple[int, int]] = []

        @self._enum_cb
        def on_window(hwnd: int, _lparam: int) -> bool:
            if hwnd and self._user32.IsWindowVisible(hwnd):
                pid = self.window_pid(int(hwnd))
                if pid > 0:
                    found.append((int(hwnd), pid))
            return True

        self._user32.EnumWindows(on_window, 0)
        return found

    def process_image_path(self, pid: int) -> str | None:
        if pid <= 0:
            return None
        handle = self._kernel32.OpenProcess(_PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            return None
        try:
            size = self._wintypes.DWORD(1024)
            buf = self._ctypes.create_unicode_buffer(size.value)
            if not self._kernel32.QueryFullProcessImageNameW(handle, 0, buf, self._ctypes.byref(size)):
                return None
            return buf.value[: size.value]
        finally:
            self._kernel32.CloseHandle(handle)


class WinFrontApp:
    """Windows frontmost-window reader and restorer for CLI confirmations (#1834).

    `front_target()` returns `(pid, hwnd)` from a single observation and
    `activate_target()` only activates that exact window, failing closed if the
    window closed, became hidden, or changed process instead of falling back to
    a sibling window of the same PID.
    """

    def __init__(self, api: Any = None) -> None:
        self._api = api

    def _win(self) -> Any:
        if self._api is None:
            self._api = _Win32Api()
        return self._api

    def front_target(self) -> tuple[int, int] | None:
        """The foreground window's `(pid, hwnd)` from one observation, or None."""
        try:
            api = self._win()
            hwnd = int(api.foreground_hwnd() or 0)
            if hwnd <= 0:
                return None
            pid = int(api.window_pid(hwnd) or 0)
            if pid <= 0:
                return None
            return (pid, hwnd)
        except Exception:
            return None

    def front_pid(self) -> int | None:
        target = self.front_target()
        return target[0] if target is not None else None

    def _activate_hwnd(self, api: Any, pid: int, hwnd: int) -> bool:
        if api.is_iconic(hwnd):
            api.restore_window(hwnd)
        api.allow_foreground(pid)
        ok = bool(api.set_foreground(hwnd))
        if not ok:
            api.bring_to_top(hwnd)
            ok = bool(api.set_foreground(hwnd))
        return ok

    def activate_target(self, target: FrontTarget) -> bool:
        """Activate an exact `(pid, hwnd)` target; fail closed if that window
        is gone, hidden, or now owned by another process."""
        if not isinstance(target, tuple):
            return self.activate(target)
        pid, hwnd = target
        try:
            if pid <= 0 or hwnd <= 0:
                return False
            api = self._win()
            if not (api.is_window(hwnd) and api.is_visible(hwnd) and int(api.window_pid(hwnd) or 0) == pid):
                return False
            return self._activate_hwnd(api, pid, hwnd)
        except Exception:
            return False

    def activate(self, pid: int) -> bool:
        try:
            if pid <= 0:
                return False
            api = self._win()
            hwnd = next((h for h, wpid in api.visible_top_windows() if wpid == pid and h > 0), None)
            if hwnd is None:
                return False
            return self._activate_hwnd(api, pid, hwnd)
        except Exception:
            return False

    def open_app(self, pid: int) -> bool:
        # Never relaunch an executable on Windows: unlike macOS `open -b`,
        # running the .exe again would often open a second window.
        return False

    def bundle_id(self, pid: int) -> str | None:
        """Executable file name (lowercase, no directory path), None if unreadable."""
        try:
            path = self._win().process_image_path(pid)
        except Exception:
            return None
        if not path:
            return None
        name = ntpath.basename(path).strip().lower()
        return name if _WIN_EXE.fullmatch(name) else None

    def app_name(self, pid: int) -> str | None:
        """Printable executable stem for prompts (at most 60 chars, no paths)."""
        try:
            path = self._win().process_image_path(pid)
        except Exception:
            return None
        if not path:
            return None
        base = ntpath.basename(path)
        stem = base[:-4] if base.lower().endswith(".exe") else base
        clean = "".join(ch for ch in stem if ch.isprintable())[:60].strip()
        return clean or None


def make_front_app() -> FrontApp | None:
    if sys.platform == "darwin":
        return MacFrontApp()
    if sys.platform == "win32":
        return WinFrontApp()
    return None
