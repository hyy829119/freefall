"""Offline tests for reasoning-only empty replies on openai-compatible planners (#2895)."""

from __future__ import annotations

import asyncio
import json

import httpx
import pytest

from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.brain.loop import Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.decide.local import LocalDecider
from freefall.providers._http import aclose_all
from freefall.providers.base import Message, StreamTiming
from freefall.providers.openai_compatible import OpenAICompatibleProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.tasks import TaskStore
from freefall.types import Frame


def _sse(events: list[dict]) -> bytes:
    return "".join(f"data: {json.dumps(ev)}\n\n" for ev in events).encode("utf-8") + b"data: [DONE]\n\n"


@pytest.mark.parametrize("field", ["reasoning_content", "reasoning"])
def test_openai_compatible_records_reasoning_deltas_and_tokens(field, monkeypatch):
    payload = _sse(
        [
            {"choices": [{"delta": {field: "thinking about blank window..."}, "finish_reason": None}]},
            {"choices": [{"delta": {}, "finish_reason": "length"}]},
            {
                "choices": [],
                "usage": {
                    "prompt_tokens": 1200,
                    "completion_tokens": 800,
                    "completion_tokens_details": {"reasoning_tokens": 790},
                },
            },
        ]
    )
    transport = httpx.MockTransport(lambda req: httpx.Response(200, content=payload))
    real_client = httpx.AsyncClient
    monkeypatch.setattr(httpx, "AsyncClient", lambda *a, **kw: real_client(*a, transport=transport, **kw))

    async def run():
        p = OpenAICompatibleProvider("zai-org/glm-5.3-flash", "k", "http://127.0.0.1:8000/v1")
        try:
            chunks = [c async for c in p.stream([Message("user", "hi")])]
        finally:
            await aclose_all()
        return chunks, p.timing

    chunks, timing = asyncio.run(run())
    assert chunks == []
    assert timing.reasoning_chars > 0
    assert timing.reasoning_tokens == 790
    assert timing.truncated is True


def test_planner_loop_names_reasoning_only_empty_reply(tmp_path):
    class ReasoningOnlyProvider:
        name = "openai-compatible:zai-org/glm-5.3-flash"
        supports_images = True
        supports_audio_in = False
        coordinate_space = "pixels"

        def __init__(self, reasoning_tokens: int | None, truncated: bool = False):
            self.timing = StreamTiming()
            self._rt = reasoning_tokens
            self._trunc = truncated

        async def stream(self, messages, *, images=(), tools=(), max_tokens=800):
            self.timing = StreamTiming()
            if self._rt is not None:
                self.timing.reasoning_chars = 420
                self.timing.reasoning_tokens = self._rt
                self.timing.truncated = self._trunc
            if False:
                yield ""

    async def run_case(rt, truncated):
        ring = FrameRing()
        ring.push(Frame(b"\xff\xd8\xff\xd9", 640, 480, 1.0, seq=1))
        dec = LocalDecider()
        clock = SessionClock()
        printed: list[str] = []
        brain = Brain(
            provider=ReasoningOnlyProvider(rt, truncated),
            decider=dec,
            ring=ring,
            executor=Executor(DryRunBackend(), clock),
            gate=SafetyGate(dec, live=False),
            clock=clock,
            telemetry=None,
            tasks=TaskStore(tmp_path / f"tasks_{rt}_{truncated}.sqlite"),
            killswitch=KillSwitch(),
            printer=printed.append,
            config=BrainConfig(dry_run=True, max_turns=2),
        )
        res = await brain.run("read the text in notepad")
        return res, "\n".join(printed)

    res_r, out_r = asyncio.run(run_case(790, True))
    assert "790 reasoning tokens" in out_r
    assert "hit max_tokens" in out_r
    assert "reasoning_effort" in out_r
    assert res_r.turns == 1

    res_e, out_e = asyncio.run(run_case(None, False))
    assert "the planner returned no text" in out_e
    assert res_e.turns == 1
