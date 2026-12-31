"""Offline tests for semantic waits (`wait_for` / `wait_gone`) in commands, settle, and Brain."""

from __future__ import annotations

import asyncio
from io import BytesIO

from PIL import Image

from freefall.act.executor import ExecResult, Executor
from freefall.act.quartz import DryRunBackend
from freefall.brain.loop import Brain, BrainConfig
from freefall.brain.settle import table_has_text
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.commands import GUIDE_VERBS, MUTATING, Command, Rejected, parse_line
from freefall.elements import ElementStore, ElementTable
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.types import Frame


def _frame(seq: int = 1, w: int = 800, h: int = 600, t: float = 1.0) -> Frame:
    buf = BytesIO()
    Image.new("RGB", (w, h), "white").save(buf, "JPEG")
    return Frame(buf.getvalue(), w, h, t, seq=seq, meta={"captured": t})


class _RecordingExecutor(Executor):
    def __init__(self, clock: SessionClock):
        super().__init__(DryRunBackend(), clock, KillSwitch())
        self.ran: list[dict] = []

    async def execute(self, cmd, frame):
        self.ran.append({"verb": cmd.verb, "raw": cmd.raw, "args": dict(cmd.args)})
        return ExecResult(command=cmd, posted_t=frame.t)


def test_parse_wait_for_and_wait_gone():
    c1 = parse_line('wait_for "Download complete"')
    assert isinstance(c1, Command)
    assert c1.verb == "wait_for"
    assert c1.args == {"text": "Download complete", "ms": 5000}

    c2 = parse_line('wait_gone "Loading..." 1500')
    assert isinstance(c2, Command)
    assert c2.verb == "wait_gone"
    assert c2.args == {"text": "Loading...", "ms": 1500}

    assert "wait_for" in GUIDE_VERBS and "wait_gone" in GUIDE_VERBS
    assert "wait_for" not in MUTATING and "wait_gone" not in MUTATING

    assert isinstance(parse_line('wait_for "Saved" 5001'), Rejected)
    assert isinstance(parse_line('wait_for ""'), Rejected)
    assert isinstance(parse_line('wait_for "unterminated'), Rejected)
    assert isinstance(parse_line('wait_for "Saved" click 10 20'), Rejected)


def test_table_has_text_skips_password_fields():
    tbl = ElementTable(
        table="t1",
        frame_seq=1,
        width=800,
        height=600,
        elements={
            1: {
                "role": "AXSecureTextField",
                "title": "Password",
                "value": "hunter2",
                "x": 10,
                "y": 10,
                "w": 80,
                "h": 20,
            },
            2: {"role": "password", "title": "PIN", "value": "987654", "x": 10, "y": 40, "w": 80, "h": 20},
            3: {"role": "button", "title": "Save Draft", "x": 10, "y": 80, "w": 80, "h": 20},
        },
    )
    assert table_has_text(tbl, "save draft")
    assert not table_has_text(tbl, "hunter2")
    assert not table_has_text(tbl, "987654")


def test_wait_for_resolves_when_text_appears_and_runs_next_command():
    async def go():
        clock = SessionClock()
        ring = FrameRing()
        f1 = _frame(seq=1, t=clock.now())
        ring.push(f1)
        elements = ElementStore()
        elements.put(
            ElementTable(
                "t1", 1, 800, 600, {1: {"role": "text", "title": "Loading...", "x": 10, "y": 10, "w": 50, "h": 20}}
            )
        )
        ex = _RecordingExecutor(clock)
        brain = Brain(
            provider=FakeProvider(script=['wait_for "Ready" 500\nclick 100 100\ndone "ok"\n']),
            decider=None,
            ring=ring,
            executor=ex,
            gate=SafetyGate(mode="off"),
            clock=clock,
            elements=elements,
            config=BrainConfig(dry_run=False, verify_done=False, max_turns=2, app_response_timeout_s=0.01),
            printer=lambda msg: None,
        )

        async def push_later():
            await asyncio.sleep(0.05)
            f2 = _frame(seq=2, t=clock.now())
            ring.push(f2)
            elements.put(
                ElementTable(
                    "t2", 2, 800, 600, {1: {"role": "text", "title": "Ready", "x": 10, "y": 10, "w": 50, "h": 20}}
                )
            )

        pusher = asyncio.create_task(push_later())
        res = await brain.run("wait until Ready then click")
        await pusher
        assert res.status == "done"
        assert [c["verb"] for c in ex.ran] == ["click", "done"]

    asyncio.run(go())


def test_wait_gone_timeout_skips_trailing_commands_and_gives_feedback():
    async def go():
        clock = SessionClock()
        ring = FrameRing()
        f1 = _frame(seq=1, t=clock.now())
        ring.push(f1)
        elements = ElementStore()
        elements.put(
            ElementTable("t1", 1, 800, 600, {1: {"role": "text", "title": "Busy", "x": 10, "y": 10, "w": 50, "h": 20}})
        )
        ex = _RecordingExecutor(clock)
        brain = Brain(
            provider=FakeProvider(script=['wait_gone "Busy" 60\nclick 100 100\n', 'done "stopped"\n']),
            decider=None,
            ring=ring,
            executor=ex,
            gate=SafetyGate(mode="off"),
            clock=clock,
            elements=elements,
            config=BrainConfig(dry_run=False, verify_done=False, max_turns=2, app_response_timeout_s=0.01),
            printer=lambda msg: None,
        )
        res = await brain.run("wait until Busy is gone then click")
        assert res.status == "done"
        assert [c["verb"] for c in ex.ran] == ["done"]
        assert any("wait_timeout" in line for line in brain.confirmed)

    asyncio.run(go())
