"""Exercise the native wire formats through the regular brain and dispatcher."""

import asyncio
import json
from unittest.mock import AsyncMock, Mock

import httpx
import pytest

from freefall.act.executor import ExecResult
from freefall.brain import done_state
from freefall.providers import _http
from freefall.providers.anthropic import AnthropicProvider
from freefall.providers.base import Message, ProviderError, ToolSpec
from freefall.providers.gemini import GeminiProvider
from freefall.providers.openai_responses import OpenAIResponses
from freefall.providers.openrouter import OpenRouterProvider
from freefall.providers.planner_tools import TOOLS, commands, enabled
from freefall.safety.gate import Verdict
from test_brain import make


def _sse(events: list[dict]) -> httpx.Response:
    body = "".join(f"data: {json.dumps(e)}\n\n" for e in events) + "data: [DONE]\n\n"
    return httpx.Response(200, content=body.encode(), headers={"content-type": "text/event-stream"})


@pytest.mark.parametrize(
    "provider",
    [
        OpenAIResponses("test", api_key="test"),
        OpenRouterProvider("test", "test", "https://example.invalid"),
        AnthropicProvider("test", "test", "https://example.invalid"),
        GeminiProvider("test", "test", "https://example.invalid"),
    ],
)
@pytest.mark.parametrize("planner", [True, False])
def test_wire_text_suppression_is_specific_to_planner_tools(monkeypatch, provider, planner):
    tools = list(TOOLS) if planner else [ToolSpec("test", "Test")]
    args = {"steps": ["click 5 5", "press tab"], "rationale": "not a command"}
    raw = json.dumps(args)

    def handler(req):
        body = json.loads(req.content)
        assert all(t.name in json.dumps(body["tools"]) for t in tools)
        if not planner:
            assert not {"tool_choice", "parallel_tool_calls", "toolConfig"} & body.keys()
        if isinstance(provider, OpenAIResponses):
            return _sse(
                [
                    {"type": "response.output_text.delta", "delta": "press return\n"},
                    {
                        "type": "response.completed",
                        "response": {"output": [{"type": "function_call", "name": "act_batch", "arguments": raw}]},
                    },
                ]
            )
        if isinstance(provider, OpenRouterProvider):
            return _sse(
                [
                    {
                        "choices": [
                            {
                                "delta": {
                                    "content": "press return\n",
                                    "tool_calls": [
                                        {"index": 0, "function": {"name": "act_batch", "arguments": raw[:8]}}
                                    ],
                                }
                            }
                        ]
                    },
                    {
                        "choices": [
                            {
                                "delta": {"tool_calls": [{"index": 0, "function": {"arguments": raw[8:]}}]},
                                "finish_reason": "tool_calls",
                            }
                        ]
                    },
                ]
            )
        if isinstance(provider, AnthropicProvider):
            return _sse(
                [
                    {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "press return\n"}},
                    {
                        "type": "content_block_start",
                        "index": 1,
                        "content_block": {"type": "tool_use", "name": "act_batch"},
                    },
                    *[
                        {
                            "type": "content_block_delta",
                            "index": 1,
                            "delta": {"type": "input_json_delta", "partial_json": s},
                        }
                        for s in (raw[:5], raw[5:])
                    ],
                    {"type": "content_block_stop", "index": 1},
                    {"type": "message_delta", "delta": {"stop_reason": "tool_use"}},
                    {"type": "message_stop"},
                ]
            )
        return _sse(
            [
                {
                    "candidates": [
                        {
                            "content": {
                                "parts": [
                                    {"text": "press return\n"},
                                    {"functionCall": {"name": "act_batch", "args": args}},
                                ]
                            },
                            "finishReason": "STOP",
                        }
                    ]
                }
            ]
        )

    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as client:
            monkeypatch.setattr(_http, "client", lambda *a, **kw: client)
            return [s async for s in provider.stream([Message("user", "test")], tools=tools)]

    assert asyncio.run(run()) == (["click 5 5\npress tab\n"] if planner else ["press return\n"])
    assert not enabled(provider, "off", True)
    assert enabled(provider, "auto", True)
    assert not enabled(provider, "auto", False)


@pytest.mark.parametrize(
    "calls",
    [
        [],
        [("finish", {})],
        [("act_batch", {"steps": []})],
        [("act_batch", {"steps": ["click 5 5\npress return"]})],
        [("act_batch", {"steps": ["press tab"] * 9})],
        [("unknown", {})],
        [("finish", {"answer": "ok"})] * 2,
        [("act_batch", '{"steps":[],"steps":["press return"]}')],
    ],
)
def test_invalid_calls_never_emit_lines(calls):
    with pytest.raises(ProviderError):
        commands(calls, True)
    with pytest.raises(ProviderError):
        commands([("finish", {"answer": "ok"})], False)


def planner(steps, turns=1):
    brain, provider, backend, _ = make([], max_turns=turns, planner_tools="on", verify_done=False)
    provider.planner_tools = True

    async def stream(messages, **kw):
        assert kw["tools"] == TOOLS
        if steps:
            yield commands([("act_batch", {"steps": steps})], True)
        else:
            yield commands([("finish", {"answer": "ok"})], True)

    provider.stream = stream
    return brain, backend


@pytest.mark.parametrize("accepted", [False, True])
def test_confirm_stops_tail_even_after_yes(accepted):
    brain, backend = planner(["click 10 10", "click 20 20", "click 30 30"])
    brain.gate.live = True
    brain.gate.confirm = AsyncMock(return_value=accepted)
    brain.gate.assess = AsyncMock(side_effect=[Verdict("allow"), Verdict("confirm", "payment")])
    result = asyncio.run(brain.run("test"))
    assert brain.gate.assess.await_count == 2
    assert brain.gate.confirm.await_count == 1
    assert [t.command for t in result.timings] == ["click 10 10", "click 20 20"]
    assert sum(e.kind == "mouse_down" for e in backend.posted) == 1 + accepted


@pytest.mark.parametrize("stop", ["error", "dialog", "window", "deny", "normal"])
def test_dispatch_stops_on_view_or_execution_failure(stop):
    brain, _ = planner(["click 10 10", "click 20 20", "click 30 30"])
    executed = []

    async def execute(cmd, frame):
        executed.append(cmd.raw)
        if len(executed) == 2:
            if stop == "error":
                return ExecResult(cmd, error="failed")
            if stop == "dialog":
                return ExecResult(cmd, observed={"dialog": "opened"})
            if stop == "window":
                brain.frontmost_app = lambda: "Another app"
        return ExecResult(cmd)

    brain.executor.execute = execute
    if stop == "deny":
        brain.gate.assess = AsyncMock(side_effect=[Verdict("allow"), Verdict("deny")])
    asyncio.run(brain.run("test"))
    assert executed == ["click 10 10", "click 20 20", "click 30 30"][: {"deny": 1, "normal": 3}.get(stop, 2)]


@pytest.mark.parametrize("bad", ["click 99999 1", "unknown", 'done "skip"'])
def test_bad_step_invalidates_entire_call(bad):
    brain, backend = planner(["click 10 10", bad, "click 20 20"])
    assert asyncio.run(brain.run("test")).status == "error"
    assert not backend.posted


def test_finish_uses_normal_done_checks(monkeypatch):
    brain, _ = planner([])
    check = Mock(return_value="not yet")
    monkeypatch.setattr(done_state, "unconfirmed", check)
    assert asyncio.run(brain.run("test")).status == "unverified"
    check.assert_called_once_with(brain)


def test_new_dialog_layer_stops_before_next_assessment(monkeypatch):
    brain, _ = planner(["click 10 10", "press return"])
    rows = {}
    monkeypatch.setattr(brain, "_table_now", lambda: dict(rows))

    async def execute(cmd, frame):
        rows[1] = {"role": "button", "layer": "dialog"}
        return ExecResult(cmd)

    brain.executor.execute = execute
    brain.gate.assess = AsyncMock(wraps=brain.gate.assess)
    result = asyncio.run(brain.run("test"))
    assert [t.command for t in result.timings] == ["click 10 10"]
    assert brain.gate.assess.await_count == 1


def test_read_back_failure_stops_even_when_change_check_is_advisory():
    from freefall.brain import readback

    brain, _ = planner(["click 10 10", "click 20 20"])
    brain._read_back = AsyncMock(return_value=readback.Readback(readback.FAILED, "change"))
    result = asyncio.run(brain.run("test"))
    assert brain._read_back.await_count == 1
    assert result.timings[0].extra["read_back_stop"] == "change"
    assert len(result.timings) == 1


def test_auto_escalation_native_tool_and_verified_return(monkeypatch):
    from freefall.brain import readback

    brain, fast, _, _ = make(
        ["click 100 100\n", "click 200 200\n", 'done "ok"\n'], max_turns=4, planner_tools="auto", verify_done=False
    )
    slow = brain.escalation_provider = OpenAIResponses("reasoning", api_key="test")

    replies = iter([("act_batch", {"steps": ["click 300 300", "click 400 400"]}), ("finish", {"answer": "ok"})])

    async def stream(messages, **kw):
        assert kw["tools"] == TOOLS
        yield commands([next(replies)], True)

    monkeypatch.setattr(slow, "stream", stream)

    async def verify(cmd, res, verdict):
        if cmd.raw == "click 300 300":
            return readback.Readback(readback.OK, "change")
        return None

    brain._read_back = verify
    brain.gate.assess = AsyncMock(wraps=brain.gate.assess)
    result = asyncio.run(brain.run("test"))
    assert result.status == "done"
    assert [t.command for t in result.timings] == [
        "click 100 100",
        "click 200 200",
        "click 300 300",
        "click 400 400",
        'done "ok"',
    ]
    assert brain.gate.assess.await_count == 5
    assert len(fast.calls) == 2
    assert brain.provider is fast


def test_native_turn_never_accepts_raw_text():
    brain, backend = planner([])

    async def stream(messages, **kw):
        yield "click 200 200\n"

    brain.provider.stream = stream
    assert asyncio.run(brain.run("test")).status == "error"
    assert not backend.posted


@pytest.mark.parametrize("model", ["public-reasoning", "thinking-large", "opus", "fast"])
def test_auto_uses_public_reasoning_tags_or_provider_requirement(model):
    provider = OpenRouterProvider(model, "test", "https://example.invalid")
    assert enabled(provider, "auto", False) == (model != "fast")
    provider.reasoning_required = True
    assert enabled(provider, "auto", False)
    assert not enabled(provider, "off", True)
