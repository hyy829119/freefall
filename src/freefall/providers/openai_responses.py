"""Stream text commands from the OpenAI Responses SSE endpoint."""

import asyncio
import base64
import json
import os
from dataclasses import asdict

import httpx

from . import _http
from ._http import _parse_retry_after, _safe_error_text, client
from .base import Frame, Message, ProviderError, StreamTiming, prompt_cache_key
from .planner_tools import commands, has_planner_tools

_DEFAULT_HTTP_CLIENT = client

# The reply is complete at response.completed. Its connection is kept for the
# next turn only if the response is read to its end, which follows at once; a
# server that holds it back is waited for this long.
REPLY_END_S = 0.25


async def _read_end(lines) -> None:
    try:
        async with asyncio.timeout(REPLY_END_S):
            async for _ in lines:
                pass
    except (TimeoutError, httpx.HTTPError):
        pass  # not reused; the reply itself is already complete


def image_part(frame: Frame):
    data = base64.b64encode(frame.jpeg).decode("ascii")
    return {"type": "input_image", "image_url": "data:image/jpeg;base64," + data}


def inputs(messages, images):
    items = [{"role": m.role, "content": m.content} for m in messages]
    if images:
        if not items or items[-1]["role"] != "user":
            items.append({"role": "user", "content": ""})
        text = items[-1]["content"]
        parts = [{"type": "input_text", "text": text}] if text else []
        items[-1]["content"] = parts + [image_part(f) for f in images]
    return items


class OpenAIResponses:
    planner_tools = True
    supports_images = True
    supports_audio_in = False

    def __init__(
        self,
        model="gpt-6-luna",
        *,
        api_key=None,
        base_url="https://api.openai.com/v1",
        reasoning_effort: str = "",
        cache_key: str | None = None,
    ):
        self.model = model
        self.name = f"openai:{model}"
        self.api_key = (api_key or "").strip() or None
        clean_base = (base_url or "").strip().rstrip("/")
        if len(clean_base) > len("/responses") and clean_base.lower().endswith("/responses"):
            clean_base = clean_base[: -len("/responses")].rstrip("/")
        self.base_url = clean_base
        self.reasoning_effort = (reasoning_effort or "").strip()
        self._drop_reasoning = False
        self.prompt_cache_key = prompt_cache_key(cache_key)

    def set_cache_key(self, seed: str | None) -> None:
        self.prompt_cache_key = prompt_cache_key(seed)

    @staticmethod
    def _is_reasoning_rejection(status: int, reason: str) -> bool:
        if status not in (400, 422):
            return False
        low = reason.lower()
        return any(
            tok in low
            for tok in (
                "reasoning",
                "unknown parameter",
                "unknown field",
                "unrecognized",
                "unsupported",
                "not supported",
            )
        )

    async def stream(
        self,
        messages: list[Message],
        *,
        images=(),
        tools=(),
        max_tokens=800,
        reasoning_effort: str | None = None,
    ):
        key = (self.api_key or os.environ.get("OPENAI_API_KEY") or "").strip()
        if not key:
            raise ProviderError("no OpenAI API key (set OPENAI_API_KEY)")
        if any(ord(c) <= 32 or ord(c) >= 127 for c in key):
            raise ProviderError("OPENAI_API_KEY must contain printable ASCII characters only (no spaces)")
        effort = (reasoning_effort if reasoning_effort is not None else self.reasoning_effort).strip()
        planner = has_planner_tools(tools)
        for attempt in range(2):
            self.timing = StreamTiming()
            body = {
                "model": self.model,
                "input": inputs(messages, images),
                "stream": True,
                "store": False,
                "max_output_tokens": max_tokens,
                "prompt_cache_key": self.prompt_cache_key,
            }
            if tools:
                body["tools"] = [{"type": "function", **asdict(t)} for t in tools]
            if planner:
                for tool in body["tools"]:
                    tool["strict"] = False
                body.update(tool_choice="required", parallel_tool_calls=False)
            if effort and not self._drop_reasoning:
                body["reasoning"] = {"effort": effort}
            c = client(self.base_url) if client is not _DEFAULT_HTTP_CLIENT else _http.client(self.base_url)
            try:
                async with c.stream(
                    "POST",
                    f"{self.base_url}/responses",
                    headers={"Authorization": f"Bearer {key}"},
                    json=body,
                ) as response:
                    self.timing.mark_headers()
                    host = httpx.URL(self.base_url).host
                    if not response.is_success:
                        # The body says why (invalid_api_key, model_not_found,
                        # rate_limit_exceeded); keys are scrubbed from it.
                        reason = _safe_error_text(await response.aread(), limit=200)
                        if (
                            attempt == 0
                            and "reasoning" in body
                            and self._is_reasoning_rejection(response.status_code, reason)
                        ):
                            self._drop_reasoning = True
                            continue
                        raise ProviderError(
                            f"HTTP {response.status_code} from {host}" + (f": {reason}" if reason else ""),
                            status=response.status_code,
                            retry_after=_parse_retry_after(response.headers.get("retry-after")),
                        )
                    saw_event = False
                    lines = response.aiter_lines()
                    async for line in lines:
                        if not line.startswith("data:"):
                            continue
                        data = line[5:].strip()
                        if data == "[DONE]":
                            if planner:
                                raise ProviderError("Missing completed tool response")
                            self.timing.mark_done()
                            return
                        try:
                            event = json.loads(data)
                        except json.JSONDecodeError:
                            raise ProviderError(f"{host} sent a reply that is not valid JSON") from None
                        if not isinstance(event, dict) or not isinstance(event.get("type"), str):
                            raise ProviderError("OpenAI Responses: malformed SSE event")
                        saw_event = True
                        kind = event["type"]
                        if planner and kind == "response.function_call_arguments.delta":
                            self.timing.mark_token()
                        elif kind == "response.output_text.delta" and not planner:
                            delta = event.get("delta")
                            if not isinstance(delta, str):
                                raise ProviderError("OpenAI Responses: malformed text delta event")
                            self.timing.mark_token()
                            yield delta
                        elif kind == "response.completed":
                            resp = event.get("response")
                            if not isinstance(resp, dict):
                                raise ProviderError("OpenAI Responses: malformed completed event")
                            self.timing.mark_done()
                            usage = resp.get("usage")
                            if isinstance(usage, dict):
                                self.timing.input_tokens = usage.get("input_tokens")
                                self.timing.output_tokens = usage.get("output_tokens")
                                details = usage.get("input_tokens_details")
                                cached = details.get("cached_tokens") if isinstance(details, dict) else None
                                if isinstance(cached, int) and not isinstance(cached, bool) and cached >= 0:
                                    self.timing.cached_tokens = cached
                            await _read_end(lines)
                            if planner:
                                calls = [
                                    (item.get("name"), item.get("arguments"))
                                    for item in resp.get("output", [])
                                    if item.get("type") == "function_call"
                                ]
                                yield commands(calls, resp.get("status", "completed") == "completed")
                            return
                        elif kind in (
                            "error",
                            "response.failed",
                            "response.incomplete",
                            "response.refusal.done",
                        ):
                            raise ProviderError(f"OpenAI Responses: {kind}" + _event_reason(event))
                    if not saw_event:
                        kind = response.headers.get("content-type", "").split(";")[0] or "no content type"
                        raise ProviderError(f"{host} sent no stream events (reply type {kind})")
                    raise ProviderError("Responses stream ended prematurely")
            except httpx.HTTPError as exc:
                if isinstance(exc, _http.DEAD_CONNECTION):
                    await _http.retire(c)
                raise ProviderError(f"OpenAI Responses: {type(exc).__name__}") from exc


def _event_reason(event: dict) -> str:
    """Return a scrubbed reason for a failed stream, or an empty string."""
    err = event.get("error")
    if not isinstance(err, dict):
        response = event.get("response")
        err = response.get("error") or response.get("incomplete_details") if isinstance(response, dict) else None
    if not isinstance(err, dict) and event.get("type") == "error":
        # Responses puts these fields on the event itself. Never echo the whole event.
        message = event.get("message")
        code = event.get("code")
        if isinstance(message, str) and message.strip():
            err = {"message": message, "code": code}
        elif isinstance(code, str) and code.strip():
            err = {"message": code}
    if not isinstance(err, dict):
        return ""
    text = _safe_error_text(json.dumps({"error": err}).encode(), limit=200)
    return f": {text}" if text else ""


def create(model, config):
    return OpenAIResponses(
        model,
        api_key=config.api_key("openai"),
        base_url=config.base_url("openai") or "https://api.openai.com/v1",
        reasoning_effort=getattr(config, "reasoning_effort", ""),
    )
