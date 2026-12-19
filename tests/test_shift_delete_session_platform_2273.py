"""Regression test for #2273: Shift+Delete confirmation follows the session
platform, not the OS the brain process runs on."""

from __future__ import annotations

import asyncio

import pytest

from brain_host import as_brain_host
from freefall.commands import LineParser, parse_line
from freefall.decide.fake import FakeDecider
from freefall.safety.gate import SafetyGate


@pytest.mark.parametrize("host_os", ["windows", "macos", "linux"])
def test_windows_session_shift_delete_confirms_on_any_brain_host(monkeypatch, host_os):
    # Parse commands while the brain host pretends to be Windows, macOS, or Linux.
    as_brain_host(monkeypatch, host_os)
    cmd_del = parse_line("press delete", platform="windows")
    assert cmd_del.args["keys"] == ["forwarddelete"]

    cmd_shift_del = parse_line("press shift+delete", platform="windows")
    assert cmd_shift_del.args["keys"] == ["shift", "forwarddelete"]

    # Backspace remains distinct from forward delete on Windows sessions.
    cmd_shift_bksp = parse_line("press shift+backspace", platform="windows")
    assert cmd_shift_bksp.args["keys"] == ["shift", "delete"]

    # LineParser forwards session platform the same way (matching clients/brain/lines).
    parser = LineParser(width=1280, height=720, platform="windows")
    parsed = parser.feed("press shift+delete\n")
    assert len(parsed) == 1
    assert parsed[0].args["keys"] == ["shift", "forwarddelete"]

    # Pin brain_host to match the gate's platform for conftest's OS-independence check,
    # then verify the commands parsed above under `host_os` trigger the Windows rules.
    as_brain_host(monkeypatch, "windows")
    gate = SafetyGate(FakeDecider(), mode="off", platform="windows")
    assert asyncio.run(gate.assess(cmd_del, context="")).action == "allow"
    verdict = asyncio.run(gate.assess(cmd_shift_del, context=""))
    assert verdict.action == "confirm", (host_os, verdict)
    assert asyncio.run(gate.assess(cmd_shift_bksp, context="")).action == "allow"


@pytest.mark.parametrize("host_os", ["windows", "macos", "linux"])
def test_macos_session_is_not_affected_by_windows_brain_host(monkeypatch, host_os):
    as_brain_host(monkeypatch, host_os)
    cmd_shift_del = parse_line("press shift+delete", platform="macos")
    assert cmd_shift_del.args["keys"] == ["shift", "delete"]
    cmd_cmd_del = parse_line("press cmd+delete", platform="macos")
    assert cmd_cmd_del.args["keys"] == ["cmd", "delete"]

    as_brain_host(monkeypatch, "macos")
    gate = SafetyGate(FakeDecider(), mode="off", platform="macos")
    assert asyncio.run(gate.assess(cmd_shift_del, context="")).action == "allow"
    assert asyncio.run(gate.assess(cmd_cmd_del, context="")).action == "confirm"
