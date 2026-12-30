"""Offline tests for typed stop words (#3627) and Guide reply truncation (#3646)."""

from __future__ import annotations

import asyncio
import json
from unittest.mock import AsyncMock

import pytest

from freefall.config import Config
from freefall.server.session import Session, guide_reply


def _make_session(tmp_path):
    cfg = Config()
    cfg.data_dir = str(tmp_path)
    sent: list[dict] = []

    async def fake_send(msg: dict):
        sent.append(msg)

    s = Session(cfg, fake_send)
    s.ready = True
    return s, sent


@pytest.mark.parametrize("text", ["stop", "Stop.", "cancel", "停止", "停下"])
def test_typed_stop_ends_running_task_without_starting_new_one(tmp_path, text: str):
    s, _ = _make_session(tmp_path)
    s.turn_busy = lambda: True  # type: ignore[method-assign]
    s.stop = AsyncMock()  # type: ignore[method-assign]
    s.start = AsyncMock()  # type: ignore[method-assign]

    asyncio.run(s.receive(json.dumps({"type": "input.text.append", "data": {"text": text}})))

    s.stop.assert_awaited_once()
    s.start.assert_not_awaited()


@pytest.mark.parametrize(
    "data",
    [
        {"text": "stop the timer"},
        {"text": "stop", "replay": True},
    ],
)
def test_typed_non_stop_or_replay_goes_to_start(tmp_path, data: dict):
    s, _ = _make_session(tmp_path)
    s.turn_busy = lambda: True  # type: ignore[method-assign]
    s.stop = AsyncMock()  # type: ignore[method-assign]
    s.start = AsyncMock()  # type: ignore[method-assign]

    asyncio.run(s.receive(json.dumps({"type": "input.text.append", "data": data})))

    s.stop.assert_not_awaited()
    s.start.assert_awaited_once()


def test_typed_stop_when_idle_does_not_call_stop(tmp_path):
    s, _ = _make_session(tmp_path)
    s.turn_busy = lambda: False  # type: ignore[method-assign]
    s.stop = AsyncMock()  # type: ignore[method-assign]
    s.start = AsyncMock()  # type: ignore[method-assign]

    asyncio.run(s.receive(json.dumps({"type": "input.text.append", "data": {"text": "stop"}})))

    s.stop.assert_not_awaited()
    s.start.assert_awaited_once()


def test_guide_reply_keeps_trailing_instruction_and_last_explicit_pointer_label():
    answer = 'answer "Open the report." (ok)'
    assert guide_reply([]) == "(nothing)"
    assert guide_reply([answer]) == answer
    assert guide_reply([answer, "point #2 (ok)", 'point #3 "Hidden" (error: refused)']) == answer

    tail = "Use the highlighted control to choose which rows to display."
    long_answer = f'answer "{"Compare the totals for each month. " * 18}{tail}" (ok)'
    shown_after = guide_reply([long_answer, 'point #2 "Filters" (ok)'])
    assert len(shown_after) <= 600
    assert "omitted" in shown_after and tail in shown_after and "Filters" in shown_after and "#2" not in shown_after

    shown_before = guide_reply(['point #2 "Sort by date" (ok)', long_answer])
    assert len(shown_before) <= 600
    assert (
        "omitted" in shown_before
        and tail in shown_before
        and "Sort by date" in shown_before
        and "#2" not in shown_before
    )
