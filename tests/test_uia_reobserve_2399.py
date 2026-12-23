"""Offline tests for UIA stale-target and transient UIA error re-observe recovery (#2399)."""

from __future__ import annotations

import asyncio
from unittest.mock import AsyncMock

from freefall.brain.loop import Brain, BrainConfig
from freefall.clock import ActionTiming, SessionClock
from freefall.commands import Command
from freefall.config import Config
from freefall.decide.local import LocalDecider
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.server.dispatch import MAX_RECOVERIES, RECOVERY_HINTS, SessionBrain, WireSink, recoverable
from freefall.server.session import Session
from freefall.types import Frame


def test_recoverable_covers_uia_and_element_capability_errors_in_background_only():
    assert recoverable("uia: act: 0x80131509", "background") == RECOVERY_HINTS["uia"]
    assert recoverable("uia: act: 0x80131509", "dry-run") == RECOVERY_HINTS["uia"]
    assert recoverable("uia: act: 0x80131509", "drive") is None

    hint = recoverable("bad_command: element takes no text", "background")
    assert hint is not None and "element" in hint
    assert recoverable("bad_command: element takes no text", "drive") is None

    # Arbitrary bad commands and security/privacy refusals must never become recoverable.
    for non_recoverable in (
        "bad_command: nothing is posted in this mode",
        "secure_field",
        "off_target_window",
        "stale_target",
        "deny",
    ):
        assert recoverable(non_recoverable, "background") is None, non_recoverable


def test_dispatch_recovers_from_uia_error_and_stale_target_without_aborting(monkeypatch, tmp_path):
    async def run():
        s = Session(Config(provider="fake:demo", decider="local"), AsyncMock())
        s.mode = "background"
        s.modes = {"background", "dry-run"}
        s.capabilities = {"ax.elements"}
        f1 = Frame(b"f1", 800, 600, 1.0, seq=1)
        s.ring.push(f1)

        ks = KillSwitch()
        brain = SessionBrain(
            provider=FakeProvider(),
            decider=LocalDecider(),
            ring=s.ring,
            executor=WireSink(s),
            gate=SafetyGate(LocalDecider(), live=True, confirmations=False),
            clock=SessionClock(),
            telemetry=None,
            tasks=s.tasks,
            killswitch=ks,
            printer=lambda _: None,
            config=BrainConfig(dry_run=False),
        )
        brain.report = AsyncMock()

        async def fake_super_dispatch(self, cmd, timing, frame, assessment, plan):
            timing.extra["error"] = next_error[0]

        monkeypatch.setattr(Brain, "_dispatch", fake_super_dispatch)

        # 1. Transient Firefox UIA failure recovers with fresh-frame wait and planner feedback.
        next_error = ["uia: act: 0x80131509"]
        f2 = Frame(b"f2", 800, 600, 2.0, seq=2)
        asyncio.get_running_loop().call_soon(s.ring.push, f2)
        cmd = Command(
            verb="el_type",
            args={"el": 85, "text": "hello", "table": 1, "element": {"x": 10, "y": 10, "w": 40, "h": 20}},
            raw='type #85 "hello"',
        )
        await brain._dispatch(cmd, ActionTiming(turn=1, index=0, command=cmd.raw), f1, None, {})
        assert not ks.stopped
        assert brain._recoveries == 1
        assert any("uia" in fb and "element" in fb for fb in brain.feedback)

        # 2. stale_target waits for fresh frame and appends explicit element-refresh feedback.
        brain.interrupted.clear()
        brain._refused_turn = False
        next_error[0] = "stale_target"
        f3 = Frame(b"f3", 800, 600, 3.0, seq=3)
        asyncio.get_running_loop().call_soon(s.ring.push, f3)
        cmd2 = Command(
            verb="el_type",
            args={"el": 55, "text": "hello", "table": 1, "element": {"x": 10, "y": 10, "w": 40, "h": 20}},
            raw='type #55 "hello"',
        )
        await brain._dispatch(cmd2, ActionTiming(turn=2, index=0, command=cmd2.raw), f2, None, {})
        assert not ks.stopped
        assert any("stale_target" in fb and "refreshed" in fb for fb in brain.feedback)

        # 3. Repeated UIA failures past MAX_RECOVERIES still fail closed and stop.
        next_error[0] = "bad_command: element takes no text"
        for i in range(MAX_RECOVERIES):
            brain.interrupted.clear()
            brain._refused_turn = False
            nxt = Frame(b"fn", 800, 600, 4.0 + i, seq=4 + i)
            asyncio.get_running_loop().call_soon(s.ring.push, nxt)
            await brain._dispatch(
                cmd2,
                ActionTiming(turn=3 + i, index=0, command=cmd2.raw),
                Frame(b"p", 800, 600, 3.0 + i, seq=3 + i),
                None,
                {},
            )
        assert ks.stopped

    asyncio.run(run())
