"""Fail-closed Win32 focused-control probe for Windows CLI live mode (#1260).

When `freefall run --live` runs on Windows without the Rust desktop client,
macOS AX is unavailable and the safety gate previously treated every focused
control as unknown (confirm-gating every `type` containing spaces). This module
inspects only the foreground thread's focused Win32 control class, style flags
(`ES_PASSWORD`, `ES_MULTILINE`), and owning process name via `ctypes` without
ever reading control text or password values:

- Password controls (`ES_PASSWORD`) and password-manager processes report
  `{"role": "password_field"}` (no title/value), forcing mandatory confirmation.
- Recognised native edit/document controls (`Edit`, `RichEditD2DPT`,
  `RichEdit20W`, `RichEdit50W`, `Scintilla`) report `text_area` or `text_field`.
- All other controls (browsers, dialogs, buttons, unknown wrappers, or read
  errors) return `None` so the safety gate fails closed (`focused element is unknown`).
"""

from __future__ import annotations

import sys

GWL_STYLE = -16
ES_MULTILINE = 0x0004
ES_PASSWORD = 0x0020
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


def classify_win32_focus(
    class_name: str,
    style: int,
    window_title: str = "",
    process_name: str = "",
) -> dict | None:
    """Classify a focused Win32 control purely from OS-neutral metadata.

    Returns an element dict suitable for `SafetyGate`, or `None` (fail closed)
    whenever the focused control cannot be safely identified as a native text
    control or password field.
    """
    proc = (process_name or "").strip().replace("\\", "/").rsplit("/", 1)[-1].lower()
    if proc in PASSWORD_MANAGER_PROCESSES:
        return {"role": "password_field"}

    cls = (class_name or "").strip().lower()
    if cls not in MULTILINE_EDIT_CLASSES and cls not in EDIT_CLASSES:
        return None

    if style & ES_PASSWORD:
        return {"role": "password_field"}

    role = "text_area" if (cls in MULTILINE_EDIT_CLASSES or (style & ES_MULTILINE)) else "text_field"
    title = "".join(ch for ch in (window_title or "") if ch.isprintable()).strip()[:60]
    out: dict[str, str] = {"role": role}
    if title:
        out["title"] = title
    return out


def read_windows_focus() -> dict | None:
    """Best-effort, fail-closed Win32 focused-control probe (Windows only)."""
    if sys.platform != "win32":
        return None
    try:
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

        user32 = ctypes.windll.user32
        kernel32 = ctypes.windll.kernel32
        fg = user32.GetForegroundWindow()
        if not fg:
            return None

        pid = wintypes.DWORD(0)
        tid = user32.GetWindowThreadProcessId(fg, ctypes.byref(pid))
        if not tid:
            return None

        gui = GUITHREADINFO()
        gui.cbSize = ctypes.sizeof(GUITHREADINFO)
        hwnd = fg
        if user32.GetGUIThreadInfo(tid, ctypes.byref(gui)):
            hwnd = gui.hwndFocus or gui.hwndCaret or fg

        cls_buf = ctypes.create_unicode_buffer(128)
        cls_len = user32.GetClassNameW(hwnd, cls_buf, len(cls_buf))
        class_name = cls_buf.value[:cls_len] if cls_len > 0 else ""

        style = int(user32.GetWindowLongW(hwnd, GWL_STYLE))

        # Read ONLY the top-level window title, never GetWindowTextW on the
        # focused child control, so typed text or passwords are never read.
        title_buf = ctypes.create_unicode_buffer(128)
        title_len = user32.GetWindowTextW(fg, title_buf, len(title_buf))
        window_title = title_buf.value[:title_len] if title_len > 0 else ""

        process_name = ""
        if pid.value:
            proc_handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid.value)
            if proc_handle:
                try:
                    path_buf = ctypes.create_unicode_buffer(260)
                    size = wintypes.DWORD(len(path_buf))
                    if kernel32.QueryFullProcessImageNameW(proc_handle, 0, path_buf, ctypes.byref(size)):
                        process_name = path_buf.value[: size.value]
                finally:
                    kernel32.CloseHandle(proc_handle)

        return classify_win32_focus(class_name, style, window_title, process_name)
    except Exception:
        return None
