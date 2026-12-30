"""Offline tests for Batch 3: Live send failure cleanup (#3180), Live tool_check
frame hold guard (#3510), and ordered ax.elements rejection of delayed tables (#2676)."""

from __future__ import annotations

import asyncio
import json
import time
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from freefall.commands import parse_line
from freefall.config import Config
from freefall.live.agent import LiveAgent
from freefall.live.fake import FakeLiveBackend
from freefall.server.session import Session
from freefall.types import Frame
from test_elements import FIELD, SEARCH, SEND, H, W, payload
from test_live import jpeg, local_session


class _RecordingDecider:
    def __init__(self, probability: float = 0.9):
        self.probability = probability
        self.calls: list[Frame] = []

    async def decide(self, questions, images=()):
        self.calls.extend(images)
        return [SimpleNamespace(probability=self.probability)]


def _make_agent():
    s, _ = local_session()
    decider = _RecordingDecider()
    agent = LiveAgent(s, FakeLiveBackend(), None, decider)
    return s, agent, decider


# ----------------------------------------------------------- #3180 keepalive/frame send failure
def test_failed_keepalive_frame_send_stops_live_cleanly():
    async def run():
        s, _ = local_session()
        s.emit = AsyncMock()
        orig_wait = s.ring.wait_for

        async def fast_wait(pred, timeout=5):
            return await orig_wait(pred, min(timeout, 0.05))

        s.ring.wait_for = fast_wait
        await s.live_start()
        agent = s.live
        assert agent is not None
        agent.keepalive_s = 0.0
        agent.idle_gap_s = 0.0
        agent.backend.max_fps = 50.0
        s.ring.push(Frame(jpeg(), 1280, 831, s.clock.now()))
        await asyncio.sleep(0.15)

        agent.backend.idle_s = 999.0

        async def refuse(frame, note=""):
            raise ConnectionError("keepalive socket closed")

        agent.backend.send_frame = refuse
        task = next(t for t in agent.loops if t.get_coro().__name__ == "_frames")
        await asyncio.wait_for(task, 2)

        assert task.exception() is None
        assert s.live is None
        live_states = [call.kwargs for call in s.emit.await_args_list if call.args and call.args[0] == "live.state"]
        assert live_states and live_states[-1]["on"] is False
        assert live_states[-1]["error"] == "Live stopped: screen could not be sent"
        assert any("screen: ConnectionError" in e for e in agent.metrics.errors)

    asyncio.run(asyncio.wait_for(run(), 5))


def test_keepalive_frame_returning_false_keeps_live_running():
    async def run():
        s, _ = local_session()
        s.emit = AsyncMock()
        orig_wait = s.ring.wait_for

        async def fast_wait(pred, timeout=5):
            return await orig_wait(pred, min(timeout, 0.05))

        s.ring.wait_for = fast_wait
        await s.live_start()
        agent = s.live
        assert agent is not None
        agent.keepalive_s = 0.0
        agent.idle_gap_s = 0.0
        agent.backend.max_fps = 50.0
        s.ring.push(Frame(jpeg(), 1280, 831, s.clock.now()))
        await asyncio.sleep(0.15)

        calls: list[int] = []
        agent.backend.idle_s = 999.0

        async def skip(frame, note=""):
            calls.append(1)
            return False

        agent.backend.send_frame = skip
        await asyncio.sleep(0.2)
        assert calls and s.live is agent
        await s.live_stop()

    asyncio.run(asyncio.wait_for(run(), 5))


# ----------------------------------------------------------- #3510 tool_check frame_held guard
def test_tool_check_refuses_held_and_pre_clear_stale_frames():
    async def run():
        s, agent, decider = _make_agent()
        # 1. Actively held
        s.note_frames_held("password field")
        agent.last_act_t = s.clock.now()
        t0 = time.monotonic()
        res = await agent.tool_check("Is it done?")
        assert res["ok"] is False and "password field" in res["error"]
        assert decider.calls == []
        assert time.monotonic() - t0 < 0.5

        # 2. Cleared, but newest frame is still pre-clear stale generation
        s.note_frames_held(None)
        res_stale = await agent.tool_check("Is it done?")
        assert res_stale["ok"] is False
        assert decider.calls == []

        # 3. Fresh post-clear frame succeeds
        fresh = Frame(jpeg(), 1280, 831, s.clock.now() + 1.0, meta={"hold_generation": s._frame_generation})
        s.ring.push(fresh)
        agent.last_act_t = None
        res_ok = await agent.tool_check("Is it done?")
        assert res_ok == {"ok": True, "answer": "yes", "probability": 0.9}
        assert decider.calls == [fresh]

    asyncio.run(asyncio.wait_for(run(), 5))


def test_tool_check_wakes_and_refuses_when_hold_begins_mid_wait():
    async def run():
        s, agent, decider = _make_agent()
        f0 = s.ring.newest()
        assert f0 is not None
        agent.last_act_t = f0.t

        async def start_hold():
            await asyncio.sleep(0.05)
            s.note_frames_held("password field")

        trigger = asyncio.create_task(start_hold())
        t0 = time.monotonic()
        res = await agent.tool_check("Is it done?")
        elapsed = time.monotonic() - t0
        await trigger

        assert res["ok"] is False and "password field" in res["error"]
        assert decider.calls == []
        assert elapsed < 0.5

    asyncio.run(asyncio.wait_for(run(), 5))


# ----------------------------------------------------------- #2676 ordered ax.elements
def test_delayed_session_tables_cannot_restore_obsolete_controls(tmp_path):
    async def run():
        cfg = Config(provider="fake", decider="fake")
        cfg.data_dir = str(tmp_path)
        session = Session(cfg, AsyncMock())
        try:
            session.ready = True
            session.target_app = "Fixture"
            store = session.elements

            async def receive(data):
                await session.receive(json.dumps(dict(type="ax.elements", data=data)))

            await receive(payload(SEARCH, table="current", seq=20))
            current = store.latest
            waiter = asyncio.create_task(store.next_table(current))
            await asyncio.sleep(0)

            late = payload(dict(SEND, n=2), table="late", seq=19)
            await receive(late)
            with pytest.raises(ValueError):
                await receive(dict(late, elements=None))
            await receive(dict(table="current", frame_seq=22, frame=[W, H], unchanged=True))
            await receive(dict(table="current", frame_seq=21, frame=[W, H], unchanged=True))
            await receive(dict(late, frame_seq=21))
            await asyncio.sleep(0)

            assert not waiter.done()
            assert store.latest is current and current.frame_seq == 22
            assert store.received == 2
            assert parse_line("press #2", elements=store.latest).args["element"]["title"] == "Search"

            # Same frame_seq can still legitimately update the table; clear() resets ordering.
            await receive(payload(FIELD, table="updated", seq=22))
            assert (await asyncio.wait_for(waiter, 2)).table == "updated"
            store.clear()
            await receive(payload(SEARCH, table="restart", seq=1))
            assert store.latest is not None and store.latest.table == "restart"
        finally:
            await session.close()

    asyncio.run(run())
