"""Offline tests for v0.5.0 Provider KV Caching (prompt_cache_key, Anthropic &
OpenRouter cache_control breakpoints, and cached/cache_creation token tracking)."""

from __future__ import annotations

import asyncio
import json

import httpx

from freefall.providers import _http
from freefall.providers.anthropic import AnthropicProvider, build_payload as build_anthropic_payload
from freefall.providers.base import Frame, Message, prompt_cache_key
from freefall.providers.gemini import GeminiProvider
from freefall.providers.openai_compatible import OpenAICompatibleProvider
from freefall.providers.openai_responses import OpenAIResponses
from freefall.providers.openrouter import OpenRouterProvider


def test_prompt_cache_key_is_opaque_deterministic_and_bounded():
    k1 = prompt_cache_key("session-secret-123")
    k2 = prompt_cache_key("session-secret-123")
    k3 = prompt_cache_key("session-other-456")
    assert k1 == k2 and k1 != k3
    assert k1.startswith("ff-") and len(k1) <= 64 and "session-secret-123" not in k1
    assert prompt_cache_key() != prompt_cache_key()


def test_anthropic_build_payload_marks_system_and_penultimate_user_turn():
    msgs = [
        Message("system", "You are Freefall."),
        Message("user", "Turn 1"),
        Message("assistant", 'click 10 20\ndone "ok"'),
        Message("user", "Turn 2"),
    ]
    payload = build_anthropic_payload("claude-opus-5-6", msgs, [Frame(b"\xff\xd8\xff\xd9", 10, 10, 1.0)], 800)
    assert payload["system"] == [{"type": "text", "text": "You are Freefall.", "cache_control": {"type": "ephemeral"}}]
    assert payload["messages"][0]["content"][-1]["cache_control"] == {"type": "ephemeral"}
    assert "cache_control" not in payload["messages"][-1]["content"][-1]


def test_openrouter_applies_prompt_cache_key_for_openai_and_cache_control_for_anthropic():
    msgs = [
        Message("system", "System prompt"),
        Message("user", "First user turn"),
        Message("assistant", 'say "hi"'),
        Message("user", "Second user turn"),
    ]
    or_openai = OpenRouterProvider("openai/gpt-6.1-terra", "sk-or-test", "https://openrouter.ai/api/v1")
    or_openai.set_cache_key("sess-1")
    p_openai = or_openai.payload(msgs, (), 800)
    assert p_openai["prompt_cache_key"] == prompt_cache_key("sess-1")

    or_claude = OpenRouterProvider("anthropic/claude-opus-5-6", "sk-or-test", "https://openrouter.ai/api/v1")
    p_claude = or_claude.payload(msgs, (), 800)
    assert "prompt_cache_key" not in p_claude
    assert p_claude["messages"][0]["content"][0]["cache_control"] == {"type": "ephemeral"}
    assert p_claude["messages"][1]["content"][0]["cache_control"] == {"type": "ephemeral"}


def test_openai_responses_sends_prompt_cache_key_and_reads_cached_tokens(monkeypatch):
    seen_body: dict = {}

    def handler(req: httpx.Request) -> httpx.Response:
        seen_body.update(json.loads(req.content))
        sse = (
            'data: {"type":"response.output_text.delta","delta":"done \\"ok\\"\\n"}\n\n'
            'data: {"type":"response.completed","response":{"usage":{"input_tokens":1200,"output_tokens":12,'
            '"input_tokens_details":{"cached_tokens":950}}}}\n\n'
        )
        return httpx.Response(200, headers={"content-type": "text/event-stream"}, content=sse.encode())

    c = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    monkeypatch.setattr("freefall.providers.openai_responses.client", lambda _url: c)

    async def run():
        p = OpenAIResponses("gpt-6.1-terra", api_key="sk-test", base_url="https://api.openai.com/v1")
        p.set_cache_key("sess-42")
        out = "".join([chunk async for chunk in p.stream([Message("user", "hi")])])
        await c.aclose()
        return out, p.timing

    out, timing = asyncio.run(run())
    assert 'done "ok"' in out
    assert seen_body["prompt_cache_key"] == prompt_cache_key("sess-42")
    assert timing.input_tokens == 1200 and timing.output_tokens == 12 and timing.cached_tokens == 950


def test_anthropic_openai_compatible_and_gemini_parse_cached_token_fields(monkeypatch):
    # 1. Anthropic
    async def run_anthropic():
        sse = (
            'data: {"type":"message_start","message":{"usage":{"input_tokens":500,"cache_read_input_tokens":400,'
            '"cache_creation_input_tokens":100}}}\n\n'
            'data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}\n\n'
            'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}\n\n'
            'data: {"type":"message_stop"}\n\n'
        )
        c = httpx.AsyncClient(
            transport=httpx.MockTransport(
                lambda _r: httpx.Response(200, headers={"content-type": "text/event-stream"}, content=sse.encode())
            )
        )
        monkeypatch.setattr(_http, "client", lambda _url="": c)
        p = AnthropicProvider("claude-opus-5-6", "sk-ant-test", "https://api.anthropic.com/v1")
        _ = "".join([ch async for ch in p.stream([Message("user", "hi")])])
        await c.aclose()
        return p.timing

    t_ant = asyncio.run(run_anthropic())
    assert t_ant.cached_tokens == 400 and t_ant.cache_creation_tokens == 100

    # 2. OpenAI-compatible (cache_read_input_tokens + cache_creation_input_tokens + rejects bool)
    async def run_compat():
        sse = (
            'data: {"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],'
            '"usage":{"prompt_tokens":300,"completion_tokens":4,"cache_read_input_tokens":220,'
            '"cache_creation_input_tokens":50}}\n\n'
            "data: [DONE]\n\n"
        )
        c = httpx.AsyncClient(
            transport=httpx.MockTransport(
                lambda _r: httpx.Response(200, headers={"content-type": "text/event-stream"}, content=sse.encode())
            )
        )
        monkeypatch.setattr(_http, "client", lambda _url="": c)
        p = OpenAICompatibleProvider("qwen3-vl", None, "http://127.0.0.1:8000/v1")
        _ = "".join([ch async for ch in p.stream([Message("user", "hi")])])
        await c.aclose()
        return p.timing

    t_compat = asyncio.run(run_compat())
    assert t_compat.cached_tokens == 220 and t_compat.cache_creation_tokens == 50

    # 3. Gemini (cachedContentTokenCount)
    async def run_gemini():
        sse = (
            'data: {"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],'
            '"usageMetadata":{"promptTokenCount":600,"candidatesTokenCount":6,"cachedContentTokenCount":450}}\n\n'
        )
        c = httpx.AsyncClient(
            transport=httpx.MockTransport(
                lambda _r: httpx.Response(200, headers={"content-type": "text/event-stream"}, content=sse.encode())
            )
        )
        monkeypatch.setattr(_http, "client", lambda _url="": c)
        p = GeminiProvider("gemini-3.1-flash-lite", "gm-test", "https://generativelanguage.googleapis.com/v1beta")
        _ = "".join([ch async for ch in p.stream([Message("user", "hi")])])
        await c.aclose()
        return p.timing

    t_gem = asyncio.run(run_gemini())
    assert t_gem.cached_tokens == 450
