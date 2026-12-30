"""Fail-closed Win32 focused-control probe for Windows CLI live mode (#1260).

When `freefall run --live` runs on Windows without the Rust desktop client,
macOS AX is unavailable and the safety gate previously treated every focused
control as unknown (confirm-gating every `type` containing spaces). This module
inspects only the foreground thread's focused Win32 control class, style flags
(`ES_PASSWORD`, `ES_MULTILINE`, `ES_READONLY`), dynamic password character
(`EM_GETPASSWORDCHAR` with bounded timeout), menu/move-size state, and owning
process name via explicitly typed `ctypes` signatures without ever reading
control text or password values:

- Password controls (`ES_PASSWORD` or `EM_GETPASSWORDCHAR != 0`) and
  password-manager processes report `{"role": "password_field"}` (no
  title/value), forcing mandatory confirmation even when confirmations are off.
- Recognised native edit/document controls (`Edit`, `RichEditD2DPT`,
  `RichEdit20W`, `RichEdit50W`, `Scintilla`) owned by the foreground process
  (never Freefall's own process, never during menu/move-size mode, never
  read-only, and never hidden/disabled) report `text_area` or `text_field`
  along with `(fg_hwnd, focus_hwnd, pid)` for send-time TOCTOU verification.
- All other controls (browsers, dialogs, buttons, unknown wrappers, hung or
  elevated windows, cross-process focus, or read errors) return `None` so the
  safety gate fails closed (`focused element is unknown`).
"""

from __future__ import annotations

import functools
import sys
from dataclasses import dataclass
from types import SimpleNamespace

GWL_STYLE = -16
ES_MULTILINE = 0x0004
ES_PASSWORD = 0x0020
ES_READONLY = 0x0800
EM_GETPASSWORDCHAR = 0x00D2
SMTO_ABORTIFHUNG = 0x0002
SEND_TIMEOUT_MS = 100
GUI_INMOVESIZE = 0x0002
GUI_INMENUMODE = 0x0004
GUI_SYSTEMMENUMODE = 0x0008
GUI_POPUPMENUMODE = 0x0010
GUI_UNSAFE_FLAGS = GUI_INMOVESIZE | GUI_INMENUMODE | GUI_SYSTEMMENUMODE | GUI_POPUPMENUMODE
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000

PASSWORD_MANAGER_PROCESSES = frozenset(
    {
        "1password.exe",
        "bitwarden.exe",
        "dashlane.exe",
        "enpass.exe",
        "keepass.exe",
        "keepassxc.exe",
        "lastpass.exe",
        "nordpass.exe",
        "protonpass.exe",
        "roboform.exe",
    }
)

MULTILINE_EDIT_CLASSES = frozenset(
    {
        "richeditd2dpt",
        "richedit20w",
        "richedit20a",
        "richedit50w",
        "richedit60w",
        "scintilla",
    }
)

EDIT_CLASSES = frozenset({"edit"})


@dataclass(frozen=True)
class WinFocusSnapshot:
    """Point-in-time Win32 focus identity plus OS-neutral element metadata."""

    fg_hwnd: int
    focus_hwnd: int
    pid: int
    element: dict[str, str]

    @property
    def identity(self) -> tuple[int, int, int]:
        return (self.fg_hwnd, self.focus_hwnd, self.pid)


def _exe_name(process_name: str) -> str:
    return (process_name or "").strip().replace("\\", "/").rsplit("/", 1)[-1].lower()


def classify_win32_focus(
    class_name: str,
    style: int,
    window_title: str = "",
    process_name: str = "",
    *,
    password_char: int | None = 0,
) -> dict[str, str] | None:
    """Classify a focused Win32 control purely from OS-neutral metadata.

    Returns an element dict suitable for `SafetyGate`, or `None` (fail closed)
    whenever the focused control cannot be safely identified as a native text
    control or password field.
    """
    if _exe_name(process_name) in PASSWORD_MANAGER_PROCESSES:
        return {"role": "password_field"}

    cls = (class_name or "").strip().lower()
    if cls not in MULTILINE_EDIT_CLASSES and cls not in EDIT_CLASSES:
        return None

    if style & ES_PASSWORD:
        return {"role": "password_field"}
    if password_char is None:
        return None
    if password_char != 0:
        return {"role": "password_field"}
    if style & ES_READONLY:
        return None

    role = "text_area" if (cls in MULTILINE_EDIT_CLASSES or (style & ES_MULTILINE)) else "text_field"
    title = "".join(ch for ch in (window_title or "") if ch.isprintable()).strip()[:60]
    out: dict[str, str] = {"role": role}
    if title:
        out["title"] = title
    return out


@functools.cache
def _win32() -> SimpleNamespace:
    """Typed user32/kernel32 bindings loaded on first Windows use so 64-bit
    HWND, HANDLE, and LRESULT values are never truncated to 32-bit c_int."""
    import ctypes
    from ctypes import wintypes

    class RECT(ctypes.Structure):
        _fields_ = [
            ("left", wintypes.LONG),
            ("top", wintypes.LONG),
            ("right", wintypes.LONG),
            ("bottom", wintypes.LONG),
        ]

    class GUITHREADINFO(ctypes.Structure):
        _fields_ = [
            ("cbSize", wintypes.DWORD),
            ("flags", wintypes.DWORD),
            ("hwndActive", wintypes.HWND),
            ("hwndFocus", wintypes.HWND),
            ("hwndCapture", wintypes.HWND),
            ("hwndMenuOwner", wintypes.HWND),
            ("hwndMoveSize", wintypes.HWND),
            ("hwndCaret", wintypes.HWND),
            ("rcCaret", RECT),
        ]

    user32 = ctypes.WinDLL("user32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

    user32.GetForegroundWindow.argtypes = []
    user32.GetForegroundWindow.restype = wintypes.HWND
    user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
    user32.GetWindowThreadProcessId.restype = wintypes.DWORD
    user32.GetGUIThreadInfo.argtypes = [wintypes.DWORD, ctypes.POINTER(GUITHREADINFO)]
    user32.GetGUIThreadInfo.restype = wintypes.BOOL
    user32.IsWindow.argtypes = [wintypes.HWND]
    user32.IsWindow.restype = wintypes.BOOL
    user32.IsWindowVisible.argtypes = [wintypes.HWND]
    user32.IsWindowVisible.restype = wintypes.BOOL
    user32.IsWindowEnabled.argtypes = [wintypes.HWND]
    user32.IsWindowEnabled.restype = wintypes.BOOL
    user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetClassNameW.restype = ctypes.c_int
    user32.GetWindowLongW.argtypes = [wintypes.HWND, ctypes.c_int]
    user32.GetWindowLongW.restype = wintypes.LONG
    user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetWindowTextW.restype = ctypes.c_int
    user32.SendMessageTimeoutW.argtypes = [
        wintypes.HWND,
        wintypes.UINT,
        wintypes.WPARAM,
        wintypes.LPARAM,
        wintypes.UINT,
        wintypes.UINT,
        ctypes.POINTER(ctypes.c_size_t),
    ]
    user32.SendMessageTimeoutW.restype = ctypes.c_ssize_t

    kernel32.GetCurrentProcessId.argtypes = []
    kernel32.GetCurrentProcessId.restype = wintypes.DWORD
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.QueryFullProcessImageNameW.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
    ]
    kernel32.QueryFullProcessImageNameW.restype = wintypes.BOOL
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL

    return SimpleNamespace(
        ctypes=ctypes,
        wintypes=wintypes,
        user32=user32,
        kernel32=kernel32,
        GUITHREADINFO=GUITHREADINFO,
    )


def probe_win32_focus(win: SimpleNamespace) -> WinFocusSnapshot | None:
    """Probe the focused Win32 control using a typed API namespace (or fake in tests)."""
    try:
        ctypes = win.ctypes
        wintypes = win.wintypes
        user32 = win.user32
        kernel32 = win.kernel32

        fg = user32.GetForegroundWindow()
        if not fg:
            return None

        fg_pid = wintypes.DWORD(0)
        tid = user32.GetWindowThreadProcessId(fg, ctypes.byref(fg_pid))
        if not tid or not fg_pid.value:
            return None

        # Never treat Freefall's own process/console as an editable target.
        if fg_pid.value == kernel32.GetCurrentProcessId():
            return None

        # Read process name before anything else; fail closed if OpenProcess or
        # QueryFullProcessImageNameW fails (e.g. elevated/protected password manager).
        proc_handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, fg_pid.value)
        if not proc_handle:
            return None
        try:
            path_buf = ctypes.create_unicode_buffer(32768)
            size = wintypes.DWORD(len(path_buf))
            if not kernel32.QueryFullProcessImageNameW(proc_handle, 0, path_buf, ctypes.byref(size)):
                return None
            process_name = path_buf.value[: size.value]
        finally:
            kernel32.CloseHandle(proc_handle)

        if _exe_name(process_name) in PASSWORD_MANAGER_PROCESSES:
            return WinFocusSnapshot(int(fg), 0, int(fg_pid.value), {"role": "password_field"})

        gui = win.GUITHREADINFO()
        gui.cbSize = ctypes.sizeof(win.GUITHREADINFO)
        if not user32.GetGUIThreadInfo(tid, ctypes.byref(gui)):
            return None
        if (int(gui.flags) & GUI_UNSAFE_FLAGS) or gui.hwndMenuOwner:
            return None
        hwnd = gui.hwndFocus
        if not hwnd:
            return None

        focus_pid = wintypes.DWORD(0)
        focus_tid = user32.GetWindowThreadProcessId(hwnd, ctypes.byref(focus_pid))
        if not focus_tid or focus_pid.value != fg_pid.value:
            return None

        if not (user32.IsWindow(hwnd) and user32.IsWindowVisible(hwnd) and user32.IsWindowEnabled(hwnd)):
            return None

        cls_buf = ctypes.create_unicode_buffer(128)
        cls_len = user32.GetClassNameW(hwnd, cls_buf, len(cls_buf))
        class_name = cls_buf.value[:cls_len] if cls_len > 0 else ""
        cls = class_name.strip().lower()
        if cls not in MULTILINE_EDIT_CLASSES and cls not in EDIT_CLASSES:
            return None

        style = int(user32.GetWindowLongW(hwnd, GWL_STYLE)) & 0xFFFFFFFF
        if style & ES_PASSWORD:
            return WinFocusSnapshot(int(fg), int(hwnd), int(fg_pid.value), {"role": "password_field"})

        # Check dynamic EM_SETPASSWORDCHAR with a bounded timeout; fail closed on timeout/error.
        pw_res = ctypes.c_size_t(0)
        ok = user32.SendMessageTimeoutW(
            hwnd,
            EM_GETPASSWORDCHAR,
            0,
            0,
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            ctypes.byref(pw_res),
        )
        if not ok:
            return None
        password_char = int(pw_res.value)
        if password_char != 0:
            return WinFocusSnapshot(int(fg), int(hwnd), int(fg_pid.value), {"role": "password_field"})

        # Read ONLY the top-level window title when distinct from the focused
        # edit HWND, never GetWindowTextW on an edit control itself.
        window_title = ""
        if int(fg) != int(hwnd):
            title_buf = ctypes.create_unicode_buffer(128)
            title_len = user32.GetWindowTextW(fg, title_buf, len(title_buf))
            window_title = title_buf.value[:title_len] if title_len > 0 else ""

        el = classify_win32_focus(
            class_name,
            style,
            window_title,
            process_name,
            password_char=password_char,
        )
        if el is None:
            return None
        return WinFocusSnapshot(int(fg), int(hwnd), int(fg_pid.value), el)
    except Exception:
        return None


def read_windows_focus_snapshot() -> WinFocusSnapshot | None:
    """Best-effort, fail-closed Win32 focused-control snapshot (Windows only)."""
    if sys.platform != "win32":
        return None
    try:
        return probe_win32_focus(_win32())
    except Exception:
        return None


def read_windows_focus() -> dict[str, str] | None:
    """Best-effort, fail-closed Win32 focused-control probe (Windows only)."""
    snap = read_windows_focus_snapshot()
    return dict(snap.element) if snap is not None else None
