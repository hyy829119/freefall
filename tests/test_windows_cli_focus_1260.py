"""Offline tests for fail-closed Windows CLI focused-control probe (#1260)."""

from __future__ import annotations

import asyncio

import brain_host

from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.act.win_focus import ES_MULTILINE, ES_PASSWORD, classify_win32_focus
from freefall.brain.loop import Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.commands import parse_line
from freefall.decide.local import LocalDecider
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.tasks import TaskStore
from freefall.types import Frame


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

    # Password style or password manager process always reports password_field with no title.
    assert classify_win32_focus("Edit", ES_PASSWORD, "Sign in", "app.exe") == {"role": "password_field"}
    assert classify_win32_focus("RichEditD2DPT", 0, "Vault", r"C:\Apps\1Password\1Password.exe") == {
        "role": "password_field"
    }
    assert classify_win32_focus("Edit", 0, "Vault", "KeePassXC.exe") == {"role": "password_field"}

    # Browsers, buttons, wrappers, and unknown classes fail closed to None.
    for cls in ("Chrome_WidgetWin_1", "MozillaWindowClass", "ApplicationFrameWindow", "Button", ""):
        assert classify_win32_focus(cls, 0, "Browser", "chrome.exe") is None, cls


def test_brain_and_gate_use_windows_focus_reader_for_type_while_keeping_password_floor(monkeypatch, tmp_path):
    brain_host.as_brain_host(monkeypatch, "windows")

    async def assess_with_focus(focus_dict, line: str, *, confirmations: bool = True):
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
            tasks=TaskStore(tmp_path / f"t_{abs(hash((str(focus_dict), line, confirmations)))}.sqlite"),
            killswitch=KillSwitch(),
            printer=lambda _: None,
            focus_reader=lambda: focus_dict,
            config=BrainConfig(dry_run=False, platform="windows"),
        )
        cmd = parse_line(line)
        plan = brain._plan(cmd)
        return await gate.assess(cmd, ring.newest(), **plan)

    # Notepad RichEditD2DPT: typing text with spaces no longer triggers unknown-focus confirmation.
    v_notepad = asyncio.run(
        assess_with_focus({"role": "text_area", "title": "Untitled - Notepad"}, 'type "hello from Freefall"')
    )
    assert v_notepad.action == "allow", v_notepad

    # Unknown browser wrapper (None): still fails closed and asks confirmation.
    v_unknown = asyncio.run(assess_with_focus(None, 'type "hello from Freefall"'))
    assert v_unknown.action == "confirm" and "unknown" in v_unknown.reason, v_unknown

    # Password field: ALWAYS asks confirmation even with confirmations=False.
    v_pw = asyncio.run(assess_with_focus({"role": "password_field"}, 'type "secret"', confirmations=False))
    assert v_pw.action == "confirm", v_pw
