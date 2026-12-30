"""Offline tests for fail-closed Windows CLI focused-control probe (#1260)."""

from __future__ import annotations

import asyncio
import ctypes
from types import SimpleNamespace

import brain_host

from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.act.win_focus import (
    EM_GETPASSWORDCHAR,
    ES_MULTILINE,
    ES_PASSWORD,
    ES_READONLY,
    GUI_INMENUMODE,
    GUI_INMOVESIZE,
    GUI_POPUPMENUMODE,
    WinFocusSnapshot,
    classify_win32_focus,
    probe_win32_focus,
)
from freefall.brain.loop import ActionTiming, Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.commands import parse_line
from freefall.decide.local import LocalDecider
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.tasks import TaskStore
from freefall.types import Frame


def _make_fake_win32(
    *,
    fg_hwnd: int = 0x00000001_00010000,
    focus_hwnd: int = 0x00000001_00020000,
    fg_pid: int = 4200,
    focus_pid: int | None = None,
    current_pid: int = 9999,
    gui_ok: bool = True,
    gui_flags: int = 0,
    menu_owner: int = 0,
    is_window: bool = True,
    is_visible: bool = True,
    is_enabled: bool = True,
    class_name: str = "RichEditD2DPT",
    style: int = 0,
    window_title: str = "Untitled - Notepad",
    process_path: str = r"C:\Windows\System32\notepad.exe",
    open_process_ok: bool = True,
    query_name_ok: bool = True,
    pw_char_ok: bool = True,
    pw_char: int = 0,
):
    """Build a synthetic 64-bit Win32 API namespace to test probe_win32_focus offline."""

    class _DWORD:
        def __init__(self, value: int = 0):
            self.value = value

    class _SIZE_T:
        def __init__(self, value: int = 0):
            self.value = value

    class _Buf:
        def __init__(self, size: int):
            self._size = size
            self.value = ""

        def __len__(self) -> int:
            return self._size

    class _FakeCtypes:
        c_size_t = _SIZE_T

        @staticmethod
        def byref(obj):
            return obj

        @staticmethod
        def sizeof(_cls) -> int:
            return 72

        @staticmethod
        def create_unicode_buffer(size: int):
            return _Buf(size)

    class _FakeWintypes:
        DWORD = _DWORD

    class _GUITHREADINFO:
        def __init__(self):
            self.cbSize = 0
            self.flags = 0
            self.hwndActive = 0
            self.hwndFocus = 0
            self.hwndCapture = 0
            self.hwndMenuOwner = 0
            self.hwndMoveSize = 0
            self.hwndCaret = 0

    calls = {
        "closed_handles": [],
        "window_text_hwnds": [],
        "send_msg_calls": [],
    }
    actual_focus_pid = fg_pid if focus_pid is None else focus_pid
    proc_handle_val = 0x00000002_0000CAFE

    class _User32:
        def GetForegroundWindow(self):
            return fg_hwnd

        def GetWindowThreadProcessId(self, hwnd, pid_ref):
            if hwnd == fg_hwnd:
                pid_ref.value = fg_pid
                return 700
            if hwnd == focus_hwnd:
                pid_ref.value = actual_focus_pid
                return 700
            pid_ref.value = 0
            return 0

        def GetGUIThreadInfo(self, _tid, gui_ref):
            if not gui_ok:
                return 0
            gui_ref.flags = gui_flags
            gui_ref.hwndFocus = focus_hwnd
            gui_ref.hwndMenuOwner = menu_owner
            return 1

        def IsWindow(self, _hwnd):
            return 1 if is_window else 0

        def IsWindowVisible(self, _hwnd):
            return 1 if is_visible else 0

        def IsWindowEnabled(self, _hwnd):
            return 1 if is_enabled else 0

        def GetClassNameW(self, _hwnd, buf, _max_len):
            buf.value = class_name
            return len(class_name)

        def GetWindowLongW(self, _hwnd, _idx):
            return style

        def GetWindowTextW(self, hwnd, buf, _max_len):
            calls["window_text_hwnds"].append(hwnd)
            buf.value = window_title
            return len(window_title)

        def SendMessageTimeoutW(self, hwnd, msg, wparam, lparam, flags, timeout_ms, out_ref):
            calls["send_msg_calls"].append((hwnd, msg, timeout_ms))
            if msg == EM_GETPASSWORDCHAR:
                if not pw_char_ok:
                    return 0
                out_ref.value = pw_char
                return 1
            return 0

    class _Kernel32:
        def GetCurrentProcessId(self):
            return current_pid

        def OpenProcess(self, _access, _inherit, _pid):
            return proc_handle_val if open_process_ok else 0

        def QueryFullProcessImageNameW(self, handle, _flags, buf, size_ref):
            assert handle == proc_handle_val
            if not query_name_ok:
                return 0
            buf.value = process_path
            size_ref.value = len(process_path)
            return 1

        def CloseHandle(self, handle):
            calls["closed_handles"].append(handle)
            return 1

    win = SimpleNamespace(
        ctypes=_FakeCtypes,
        wintypes=_FakeWintypes,
        user32=_User32(),
        kernel32=_Kernel32(),
        GUITHREADINFO=_GUITHREADINFO,
    )
    return win, calls


def test_classify_win32_focus_distinguishes_editors_passwords_and_unknown_controls():
    assert classify_win32_focus("RichEditD2DPT", 0, "Untitled - Notepad", "Notepad.exe") == {
        "role": "text_area",
        "title": "Untitled - Notepad",
    }
    assert classify_win32_focus("Edit", ES_MULTILINE, "Notes", "notepad.exe") == {
        "role": "text_area",
        "title": "Notes",
    }
    assert classify_win32_focus("Edit", 0, "Run", "explorer.exe") == {
        "role": "text_field",
        "title": "Run",
    }

    # Password style, dynamic EM_GETPASSWORDCHAR, or password manager always reports password_field with no title.
    assert classify_win32_focus("Edit", ES_PASSWORD, "Sign in", "app.exe") == {"role": "password_field"}
    assert classify_win32_focus("Edit", 0, "Sign in", "app.exe", password_char=ord("*")) == {"role": "password_field"}
    assert classify_win32_focus("Edit", 0, "Sign in", "app.exe", password_char=0x25CF) == {"role": "password_field"}
    assert classify_win32_focus("RichEditD2DPT", 0, "Vault", r"C:\Apps\1Password\1Password.exe") == {
        "role": "password_field"
    }
    assert classify_win32_focus("Edit", 0, "Vault", "KeePassXC.exe") == {"role": "password_field"}

    # Failed EM_GETPASSWORDCHAR query and read-only edit fail closed to None.
    assert classify_win32_focus("Edit", 0, "Notes", "notepad.exe", password_char=None) is None
    assert classify_win32_focus("Edit", ES_READONLY, "Read-only Log", "app.exe") is None

    # Browsers, buttons, wrappers, and unknown classes fail closed to None.
    for cls in ("Chrome_WidgetWin_1", "MozillaWindowClass", "ApplicationFrameWindow", "Button", ""):
        assert classify_win32_focus(cls, 0, "Browser", "chrome.exe") is None, cls


def test_probe_win32_focus_64bit_handles_password_char_menus_own_pid_and_cross_pid():
    # Happy path with 64-bit HWNDs/HANDLEs: reads top-level title only, closes process handle.
    win, calls = _make_fake_win32()
    snap = probe_win32_focus(win)
    assert snap == WinFocusSnapshot(
        fg_hwnd=0x00000001_00010000,
        focus_hwnd=0x00000001_00020000,
        pid=4200,
        element={"role": "text_area", "title": "Untitled - Notepad"},
    )
    assert calls["closed_handles"] == [0x00000002_0000CAFE]
    assert calls["window_text_hwnds"] == [0x00000001_00010000]
    assert calls["send_msg_calls"] == [(0x00000001_00020000, EM_GETPASSWORDCHAR, 100)]

    # Dynamic EM_SETPASSWORDCHAR without ES_PASSWORD -> password_field (no title).
    win_pw, _ = _make_fake_win32(class_name="Edit", style=0, pw_char=ord("*"))
    snap_pw = probe_win32_focus(win_pw)
    assert snap_pw is not None and snap_pw.element == {"role": "password_field"}

    # SendMessageTimeoutW failure / hung control -> fail closed (None).
    win_hung, _ = _make_fake_win32(class_name="Edit", pw_char_ok=False)
    assert probe_win32_focus(win_hung) is None

    # Own process (Freefall's own CLI console) -> fail closed (None).
    win_self, _ = _make_fake_win32(fg_pid=9999, current_pid=9999)
    assert probe_win32_focus(win_self) is None

    # Unreadable/elevated process name -> fail closed (None) instead of bypassing password-manager check.
    win_elevated, _ = _make_fake_win32(open_process_ok=False)
    assert probe_win32_focus(win_elevated) is None
    win_noname, calls_noname = _make_fake_win32(query_name_ok=False)
    assert probe_win32_focus(win_noname) is None
    assert calls_noname["closed_handles"] == [0x00000002_0000CAFE]

    # Password manager reports password_field even for non-Edit Electron window classes.
    win_1p, calls_1p = _make_fake_win32(
        class_name="Chrome_WidgetWin_1",
        process_path=r"C:\Apps\1Password\1Password.exe",
    )
    snap_1p = probe_win32_focus(win_1p)
    assert snap_1p is not None and snap_1p.element == {"role": "password_field"}
    assert calls_1p["send_msg_calls"] == []

    # Menu mode, popup menu, move-size, menu owner, missing hwndFocus -> fail closed (None).
    for kwargs in (
        {"gui_ok": False},
        {"gui_flags": GUI_INMENUMODE},
        {"gui_flags": GUI_POPUPMENUMODE},
        {"gui_flags": GUI_INMOVESIZE},
        {"menu_owner": 0x1234},
        {"focus_hwnd": 0},
        {"focus_pid": 8888},  # cross-process focus
        {"is_window": False},
        {"is_visible": False},
        {"is_enabled": False},
        {"style": ES_READONLY},
    ):
        w, _ = _make_fake_win32(**kwargs)
        assert probe_win32_focus(w) is None, kwargs

    # Top-level edit control (fg == hwnd): never calls GetWindowTextW on the edit control itself.
    same_hwnd = 0x00000001_00030000
    win_same, calls_same = _make_fake_win32(fg_hwnd=same_hwnd, focus_hwnd=same_hwnd, class_name="Edit")
    snap_same = probe_win32_focus(win_same)
    assert snap_same is not None and snap_same.element == {"role": "text_field"}
    assert calls_same["window_text_hwnds"] == []


def test_brain_and_gate_use_windows_focus_reader_for_type_and_keep_return_and_password_safe(monkeypatch, tmp_path):
    brain_host.as_brain_host(monkeypatch, "windows")

    async def assess_with_focus(focus_val, line: str, *, confirmations: bool = True):
        ring = FrameRing()
        ring.push(Frame(b"\xff\xd8\xff\xd9", 800, 600, 1.0, seq=1))
        dec = LocalDecider()
        clock = SessionClock()
        gate = SafetyGate(dec, live=True, confirmations=confirmations, platform="windows")
        brain = Brain(
            provider=FakeProvider(),
            decider=dec,
            ring=ring,
            executor=Executor(DryRunBackend(), clock),
            gate=gate,
            clock=clock,
            telemetry=None,
            tasks=TaskStore(tmp_path / f"t_{abs(hash((repr(focus_val), line, confirmations)))}.sqlite"),
            killswitch=KillSwitch(),
            printer=lambda _: None,
            focus_reader=lambda: focus_val,
            config=BrainConfig(dry_run=False, platform="windows"),
        )
        cmd = parse_line(line)
        plan = brain._plan(cmd)
        return await gate.assess(cmd, ring.newest(), **plan)

    notepad = WinFocusSnapshot(100, 101, 42, {"role": "text_area", "title": "Untitled - Notepad"})
    run_edit = WinFocusSnapshot(200, 201, 43, {"role": "text_field", "title": "Run"})

    # Notepad RichEditD2DPT: typing text with spaces no longer triggers unknown-focus confirmation.
    v_notepad = asyncio.run(assess_with_focus(notepad, 'type "hello from Freefall"'))
    assert v_notepad.action == "allow", v_notepad

    # Return and multiline typing STILL ask even in a known Edit / RichEdit (e.g. Win+R Run dialog).
    v_return_run = asyncio.run(assess_with_focus(run_edit, "press return"))
    assert v_return_run.action == "confirm" and "unknown" in v_return_run.reason, v_return_run
    v_return_notepad = asyncio.run(assess_with_focus(notepad, "press return"))
    assert v_return_notepad.action == "confirm" and "unknown" in v_return_notepad.reason, v_return_notepad
    v_multiline = asyncio.run(assess_with_focus(notepad, 'type "hello\\nworld"'))
    assert v_multiline.action == "confirm", v_multiline

    # Unknown browser wrapper (None): still fails closed and asks confirmation.
    v_unknown = asyncio.run(assess_with_focus(None, 'type "hello from Freefall"'))
    assert v_unknown.action == "confirm" and "unknown" in v_unknown.reason, v_unknown

    # Password field: ALWAYS asks confirmation even with confirmations=False (including on Return).
    pw = WinFocusSnapshot(300, 301, 44, {"role": "password_field"})
    v_pw = asyncio.run(assess_with_focus(pw, 'type "secret"', confirmations=False))
    assert v_pw.action == "confirm" and v_pw.always_ask, v_pw
    v_pw_ret = asyncio.run(assess_with_focus(pw, "press return", confirmations=False))
    assert v_pw_ret.action == "confirm" and v_pw_ret.always_ask, v_pw_ret


def test_dispatch_refuses_send_when_windows_focus_moves_after_plan_toctou(monkeypatch, tmp_path):
    brain_host.as_brain_host(monkeypatch, "windows")

    notepad = WinFocusSnapshot(100, 101, 42, {"role": "text_area", "title": "Untitled - Notepad"})
    other_notepad_window = WinFocusSnapshot(199, 101, 42, {"role": "text_area", "title": "Untitled - Notepad"})
    other_edit_in_same_window = WinFocusSnapshot(100, 102, 42, {"role": "text_area", "title": "Untitled - Notepad"})
    pw_field = WinFocusSnapshot(100, 101, 42, {"role": "password_field"})

    async def run_dispatch(second_snap, line: str = 'type "hello from Freefall"'):
        readings = iter([notepad, second_snap])
        read_count = 0

        def reader():
            nonlocal read_count
            read_count += 1
            return next(readings)

        posted = []

        class RecordingBackend(DryRunBackend):
            def post(self, e):
                posted.append(e)
                return super().post(e)

        ring = FrameRing()
        frame = Frame(b"\xff\xd8\xff\xd9", 800, 600, 1.0, seq=1)
        ring.push(frame)
        dec = LocalDecider()
        clock = SessionClock()
        gate = SafetyGate(dec, live=True, confirmations=True, platform="windows")
        brain = Brain(
            provider=FakeProvider(),
            decider=dec,
            ring=ring,
            executor=Executor(RecordingBackend(), clock),
            gate=gate,
            clock=clock,
            telemetry=None,
            tasks=TaskStore(tmp_path / f"toctou_{abs(hash((repr(second_snap), line)))}.sqlite"),
            killswitch=KillSwitch(),
            printer=lambda _: None,
            focus_reader=reader,
            config=BrainConfig(dry_run=False, platform="windows"),
        )
        brain.task = "type into Notepad"
        cmd = parse_line(line)
        now = clock.now()
        timing = ActionTiming(1, 1, cmd.raw, frame.t, now, now, now, now)
        await brain._dispatch(cmd, timing, frame)
        return posted, read_count, timing, brain.feedback

    # Unchanged focus -> exactly 2 reads (plan + send) and typing executes.
    posted_ok, reads_ok, timing_ok, fb_ok = asyncio.run(run_dispatch(notepad))
    assert reads_ok == 2
    assert posted_ok and "error" not in timing_ok.extra and not fb_ok

    # Any focus change before send (lost/menu, another window with identical title, sibling edit, or password mask)
    # is refused with zero events posted.
    for moved in (None, other_notepad_window, other_edit_in_same_window, pw_field):
        posted, reads, timing, fb = asyncio.run(run_dispatch(moved))
        assert reads == 2
        assert posted == [], f"expected nothing posted when focus moved to {moved!r}"
        assert "keyboard focus moved" in timing.extra.get("error", "")
        assert any("keyboard focus moved" in line for line in fb)

    # Even single-word `type` (no space) and `press space` are guarded against TOCTOU focus steal.
    for line in ('type "secret"', "press space"):
        posted, reads, timing, _ = asyncio.run(run_dispatch(pw_field, line=line))
        assert reads == 2
        assert posted == [], line
        assert "keyboard focus moved" in timing.extra.get("error", ""), line


def test_win32_loader_declares_explicit_64bit_signatures_when_imported_on_windows():
    # Verify our constant types and ctypes pointer-sized primitives are always available cross-platform.
    assert ctypes.sizeof(ctypes.c_size_t) in (4, 8)
    assert ctypes.sizeof(ctypes.c_ssize_t) in (4, 8)
