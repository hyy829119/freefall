"""Offline regression tests for voice stop-word matching, early-STT lifecycle,
and Live session audio/tool/WebSocket safety."""

from __future__ import annotations

import asyncio
import json
import struct
from unittest.mock import AsyncMock, Mock

import pytest
from websockets.exceptions import ConnectionClosedError
from websockets.frames import Close

from freefall.audio.early import EarlyTranscriber
from freefall.audio.utterance import is_stop
from freefall.config import Config
from freefall.live.agent import LiveAgent
from freefall.live.base import LiveEvent, resample_pcm16
from freefall.live.fake import FakeLiveBackend
from freefall.live.gemini import GeminiLiveBackend
from freefall.live.openai import OpenAIRealtimeBackend
from freefall.providers.gemini_live import GeminiLiveSession
from freefall.server.session import HEADER, Session
from freefall.types import Frame


def _tone(samples: int = 4800, amp: int = 8000) -> bytes:
    return struct.pack(f"<{samples}h", *((amp if i % 2 == 0 else -amp) for i in range(samples)))


def _silence(samples: int = 4800) -> bytes:
    return b"\x00\x00" * samples


def test_is_stop_matches_repeated_unspaced_cjk_and_spaced_stop_words():
    for phrase in ("停", "停停", "停停停停停", "停止停止", "停止停止停止停止停止", "stop stop stop stop", "取消取消"):
        assert is_stop(phrase), phrase
    for non_stop in ("停止运行这个程序", "stop the timer", "hello world", "停一下再继续"):
        assert not is_stop(non_stop), non_stop


def test_resample_pcm16_handles_short_odd_and_invalid_rates():
    assert resample_pcm16(b"", 24000, 16000) == b""
    assert resample_pcm16(b"\x01", 24000, 16000) == b""
    assert resample_pcm16(b"\x01\x02\x03", 24000, 24000) == b"\x01\x02"
    assert resample_pcm16(b"\x01\x02\x03\x04", 0, 16000) == b""
    assert resample_pcm16(b"\x01\x02\x03\x04", 24000, -1) == b""


def test_early_transcriber_heard_flag_and_superseded_error_retrieval():
    calls = 0

    class FlakySTT:
        async def transcribe(self, pcm: bytes, rate: int) -> str:
            nonlocal calls
            calls += 1
            if calls == 1:
                raise RuntimeError("transient stt failure")
            return "open notes"

    async def run():
        early = EarlyTranscriber(FlakySTT(), 24000, pause_ms=40, noise_db=-55.0, heard=True)
        # Because heard=True, quiet audio alone triggers the early snapshot.
        quiet = _silence(2400)  # 100 ms
        early.feed(quiet, quiet)
        assert early.stats.started == 1
        await asyncio.sleep(0)  # let first failing task finish
        # More speech followed by quiet supersedes the failed task cleanly.
        more = _tone(1200) + quiet
        early.feed(more, quiet + more)
        assert early.stats.started == 2
        assert await early.take() == "open notes"

    asyncio.run(run())


def test_live_agent_close_awaits_cancelled_tools_and_releases_acting():
    async def run():
        s = Session(Config(provider="fake:demo", decider="local", live_provider="fake:fixture"), AsyncMock())
        started = asyncio.Event()
        released = False

        async def slow_live_act(lines):
            nonlocal released
            started.set()
            try:
                await asyncio.sleep(10)
            finally:
                released = True
            return ["ok"]

        s.live_act = slow_live_act
        backend = FakeLiveBackend()
        agent = LiveAgent(s, backend, Mock(), Mock())
        await agent.start()

        # Enqueue a tool call that enters live_turn() and blocks in slow_live_act.
        await backend.q.put(LiveEvent("tool_call", call_id="c1", name="act", args={"lines": ['type "hi"']}))
        await asyncio.wait_for(started.wait(), 2.0)
        assert s.acting is True

        await agent.close()
        assert released is True
        assert s.acting is False

    asyncio.run(run())


def test_live_agent_tool_draw_checks_trailing_outcome_not_label_text():
    async def run():
        s = Session(Config(provider="fake:demo", decider="local", live_provider="fake:fixture"), AsyncMock())
        s.ring.push(Frame(b"jpeg", 800, 600, 1.0, seq=1))
        agent = LiveAgent(s, FakeLiveBackend(), Mock(), Mock())

        s.live_act = AsyncMock(return_value=['label 10 20 "Error: access denied" (ok)'])
        res_ok = await agent.tool_draw(['label 10 20 "Error: access denied"'])
        assert res_ok["ok"] is True

        s.live_act = AsyncMock(return_value=['label 10 20 "Hi" (not drawn: draw_paused)'])
        res_fail = await agent.tool_draw(['label 10 20 "Hi"'])
        assert res_fail["ok"] is False

    asyncio.run(run())


def test_live_agent_tool_check_refuses_when_frames_held():
    async def run():
        s = Session(Config(provider="fake:demo", decider="local", live_provider="fake:fixture"), AsyncMock())
        s.ring.push(Frame(b"jpeg", 800, 600, 1.0, seq=1))
        s.note_frames_held("password field visible")
        decider = AsyncMock()
        agent = LiveAgent(s, FakeLiveBackend(), Mock(), decider)

        res = await agent.tool_check("Is the form submitted?")
        assert res["ok"] is False
        assert "not sending the screen" in res["error"]
        decider.decide.assert_not_awaited()

    asyncio.run(run())


def test_openai_connect_closes_on_setup_failure_and_batches_parallel_tools(monkeypatch):
    ws = AsyncMock()
    ws.send.side_effect = RuntimeError("setup send boom")
    cm = AsyncMock()
    cm.__aenter__.return_value = ws
    monkeypatch.setattr("freefall.live.openai.connect", Mock(return_value=cm))

    async def run_connect_fail():
        b = OpenAIRealtimeBackend(api_key="k")
        with pytest.raises(RuntimeError, match="setup send boom"):
            await b.connect("sys", [])
        cm.__aexit__.assert_awaited_once()
        assert b._ws is None

    asyncio.run(run_connect_fail())

    # Parallel tool calls in one turn wait until every call_id reports its output
    # before sending a single response.create, and malformed events are skipped.
    messages = [
        json.dumps({"type": "response.output_audio.delta", "delta": "!!!not-base64!!!"}),
        json.dumps({"type": "response.output_audio.delta", "delta": 12345}),
        json.dumps({"type": "response.output_item.done", "item": "not-a-dict"}),
        json.dumps(
            {
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "t1",
                    "name": "say",
                    "arguments": "{}",
                },
            }
        ),
        json.dumps(
            {
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "t2",
                    "name": "say",
                    "arguments": "{}",
                },
            }
        ),
    ]

    async def run_parallel():
        b = OpenAIRealtimeBackend(api_key="k")
        sent: list[dict] = []

        async def record_send(payload: str):
            sent.append(json.loads(payload))

        b._ws = Mock(recv=AsyncMock(side_effect=messages), send=AsyncMock(side_effect=record_send))
        evs = b.events()
        e1 = await anext(evs)
        e2 = await anext(evs)
        assert (e1.kind, e1.call_id) == ("tool_call", "t1")
        assert (e2.kind, e2.call_id) == ("tool_call", "t2")

        await b.send_tool_result("t1", "say", {"ok": True})
        assert [m["type"] for m in sent] == ["conversation.item.create"]

        await b.send_tool_result("t2", "say", {"ok": True})
        assert [m["type"] for m in sent] == [
            "conversation.item.create",
            "conversation.item.create",
            "response.create",
        ]

    asyncio.run(run_parallel())


def test_gemini_live_skips_bad_audio_b64_and_waits_for_setup_complete(monkeypatch):
    async def run_bad_b64():
        b = GeminiLiveBackend(api_key="k")
        b.session = Mock(
            recv_message=AsyncMock(
                side_effect=[
                    {"serverContent": {"modelTurn": {"parts": [{"inlineData": {"data": "%%%invalid%%%"}}]}}},
                    {"serverContent": {"turnComplete": True}},
                ]
            )
        )
        evs = b.events()
        ev = await anext(evs)
        assert ev.kind == "turn_complete"

    asyncio.run(run_bad_b64())

    # connect() must not expose self._ws before setupComplete is received.
    async def run_setup_guard():
        seen_ws_during_setup = []
        sess = GeminiLiveSession(api_key="k", model="gemini-live-1")

        class FakeWS:
            async def send(self, _data: str) -> None:
                seen_ws_during_setup.append(sess._ws)

            async def recv(self) -> str:
                seen_ws_during_setup.append(sess._ws)
                return json.dumps({"setupComplete": {}})

        fake_ws = FakeWS()
        cm = AsyncMock()
        cm.__aenter__.return_value = fake_ws
        monkeypatch.setattr("freefall.providers.gemini_live.connect", Mock(return_value=cm))

        await sess.connect()
        assert seen_ws_during_setup == [None, None]
        assert sess._ws is fake_ws

        # _send_json retries once across a transient ConnectionClosed when a
        # resumption handle is valid and the socket rotates.
        sess.state.resumption_handle = "handle-1"
        sess.state.resumption_handle_at = sess._clock()
        rotated_ws = AsyncMock()

        async def fail_and_rotate(_payload: str):
            sess._ws = rotated_ws
            raise ConnectionClosedError(Close(1006, "dropped"), None)

        old_ws = Mock(send=AsyncMock(side_effect=fail_and_rotate))
        sess._ws = old_ws
        await sess._send_json({"ping": 1})
        rotated_ws.send.assert_awaited_once_with(json.dumps({"ping": 1}))

    asyncio.run(run_setup_guard())


def test_session_isolates_audio_and_cancels_ptt_across_live_transitions(monkeypatch):
    async def run():
        s = Session(Config(provider="fake:demo", decider="local", live_provider="fake:fixture"), AsyncMock())

        # Start an in-flight push-to-talk transcription via input.audio.end with an EarlyTranscriber.
        early = Mock()
        started_ptt = asyncio.Event()

        async def slow_take():
            started_ptt.set()
            await asyncio.sleep(10)
            return "open notes"

        early.take = slow_take
        s.early = early
        s.audio.extend(_tone(2400))
        await s.receive(json.dumps({"type": "input.audio.end", "data": {}}))
        ptt_task = s.transcription
        assert ptt_task is not None
        await asyncio.wait_for(started_ptt.wait(), 2.0)

        # Hold FakeLiveBackend.connect so we can send binary audio chunks mid-connect.
        connecting = asyncio.Event()
        release_connect = asyncio.Event()

        async def slow_connect(self, system, tools):
            connecting.set()
            await release_connect.wait()

        monkeypatch.setattr(FakeLiveBackend, "connect", slow_connect)

        start_task = asyncio.create_task(s.live_start())
        await asyncio.wait_for(connecting.wait(), 2.0)

        # In-flight PTT transcription and its attached EarlyTranscriber must be cancelled.
        await asyncio.gather(ptt_task, return_exceptions=True)
        await asyncio.sleep(0)
        assert ptt_task.cancelled()
        early.cancel.assert_called_once()

        # Audio arriving while Live is connecting must NOT accumulate in s.audio.
        pkt = HEADER.pack(2, 1.0, 1) + _tone(480)
        s.media(pkt)
        assert len(s.audio) == 0

        # Stopping Live while it is still connecting must tear down the agent cleanly.
        await s.live_stop()
        release_connect.set()
        await start_task
        assert s.live is None
        assert len(s.audio) == 0

    asyncio.run(run())
