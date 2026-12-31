"""OpenAI-compatible Chat Completions streaming: Ollama, LM Studio, vLLM, any
server that speaks /v1/chat/completions. OpenRouter subclasses this."""

from __future__ import annotations

import os
import re
from typing import Any, AsyncIterator, Sequence
from urllib.parse import urlsplit

from ..commands import model_space
from ..config import DEFAULT_BASE_URLS, _is_loopback, check_base_url
from ..redact import redact_provider_text
from ._http import sse_json
from .base import Frame, Message, ProviderError, StreamTiming, ToolSpec, prompt_cache_key, stream_status
from .planner_tools import commands, has_planner_tools

OLLAMA_PORT = 11434
# Thinking off on Ollama. /v1/chat/completions reads `reasoning_effort`
# ("none" turns thinking off; GPT-OSS maps it to "low"); the native /api/chat
# reads `think`. Ollama ignores fields it does not know, so both are sent and
# whichever this Ollama version reads takes effect.
OLLAMA_THINK_OFF = {"reasoning_effort": "none", "think": False}
_HYBRID_QWEN_VENDORS = frozenset({"qwen", "openai-compatible", "vllm", "lmstudio"})
_HYBRID_QWEN_NAME = re.compile(r"^qwen[34](?:$|[:._-]|vl|omni)")


def _is_hybrid_qwen(model: str) -> bool:
    """True for hybrid Qwen3/Qwen4 models that emit slow hidden thinking by default."""
    name = model.strip().lower().rsplit("/", 1)[-1].strip()
    return bool(_HYBRID_QWEN_NAME.match(name))


def build_payload(model: str, messages: list[Message], images: Sequence[Frame], max_tokens: int) -> dict:
    out: list[dict] = [{"role": m.role, "content": m.content} for m in messages]
    if images:
        if not out or out[-1]["role"] != "user":
            out.append({"role": "user", "content": ""})
        text = out[-1]["content"]
        parts: list[dict] = [{"type": "image_url", "image_url": {"url": f.data_url()}} for f in images]
        if text:
            parts.append({"type": "text", "text": text})
        out[-1]["content"] = parts
    return {
        "model": model,
        "messages": out,
        "stream": True,
        "max_tokens": max_tokens,
        "temperature": 0.2,
        "stream_options": {"include_usage": True},
    }


def stream_error_text(err: Any, limit: int = 200) -> str:
    """Scrubbed error text for a Chat Completions SSE `error` payload."""
    if isinstance(err, dict):
        raw = err.get("message")
        if isinstance(raw, str) and raw.strip():
            msg = raw
        else:
            label = next(
                (
                    text
                    for k in ("code", "type")
                    if (v := err.get(k)) is not None
                    and not isinstance(v, (bool, dict, list))
                    and (text := str(v).strip())
                ),
                "",
            )
            if raw is not None and not isinstance(raw, str):
                detail = str(raw)
                msg = f"{label} ({detail})" if label and label not in detail else detail
            else:
                msg = label or (raw if isinstance(raw, str) else str(err))
    else:
        msg = str(err)
    return redact_provider_text(msg)[:limit]


def _normalize_http_base_url(base_url: str) -> str:
    """Trim whitespace, trailing slashes, and an accidental `/chat/completions` suffix."""
    cleaned = (base_url or "").strip().rstrip("/")
    suffix = "/chat/completions"
    if len(cleaned) > len(suffix) and cleaned.lower().endswith(suffix):
        cleaned = cleaned[: -len(suffix)].rstrip("/")
    return cleaned


class OpenAICompatibleProvider:
    supports_images = True
    supports_audio_in = False
    vendor = "openai-compatible"

    def __init__(
        self,
        model: str,
        api_key: str | None,
        base_url: str,
        vendor: str | None = None,
        think_off: bool = False,
        reasoning_effort: str = "",
    ):
        if vendor:
            self.vendor = vendor
        # Ollama thinking models spend seconds thinking before the first
        # command line; off unless config keeps it on (is_ollama, create).
        self.think_off = think_off
        # Config reasoning_effort, only from create() below: the OpenRouter,
        # DeepSeek and Vercel subclasses build their own and never send it.
        self.reasoning_effort = reasoning_effort.strip()
        self._drop_reasoning = False
        self._drop_reasoning_effort = False
        self._drop_enable_thinking = False
        self._drop_chat_template_kwargs = False
        self.model = model
        self.name = f"{self.vendor}:{model}"
        self._key = (api_key or "").strip() or None
        self.base_url = _normalize_http_base_url(base_url)
        self.timing = StreamTiming()
        self.coordinate_space = model_space(model)
        self.prompt_cache_key = prompt_cache_key()

    def set_cache_key(self, seed: str | None) -> None:
        self.prompt_cache_key = prompt_cache_key(seed)

    def headers(self) -> dict[str, str]:
        h = {"content-type": "application/json"}
        if self._key:
            h["authorization"] = f"Bearer {self._key}"
        return h

    def payload(
        self, messages: list[Message], images: Sequence[Frame], max_tokens: int, reasoning_effort: str | None = None
    ) -> dict:
        p = build_payload(self.model, messages, images, max_tokens)
        # Precedence: explicit per-call effort (adaptive reasoning) wins;
        # otherwise Ollama think-off wins over the instance config effort
        # (unchanged); otherwise the configured effort goes out.
        if not self._drop_reasoning:
            hybrid_qwen = (
                not self._drop_enable_thinking and self.vendor in _HYBRID_QWEN_VENDORS and _is_hybrid_qwen(self.model)
            )
            if reasoning_effort is not None:
                effort = reasoning_effort.strip()
                if effort:
                    if not self._drop_reasoning_effort:
                        p["reasoning_effort"] = effort
                    if self.think_off:
                        p["think"] = effort != "none"
                    elif hybrid_qwen and effort.lower() == "none":
                        p["enable_thinking"] = False
                    if self.vendor == "vllm" and not self._drop_chat_template_kwargs:
                        p["chat_template_kwargs"] = {"enable_thinking": effort.lower() != "none"}
                elif self.think_off:
                    if not self._drop_reasoning_effort:
                        p.update(OLLAMA_THINK_OFF)
                    else:
                        p["think"] = False
                elif hybrid_qwen:
                    p["enable_thinking"] = False
            elif self.think_off:
                if not self._drop_reasoning_effort:
                    p.update(OLLAMA_THINK_OFF)
                else:
                    p["think"] = False
            elif self.reasoning_effort:
                if not self._drop_reasoning_effort:
                    p["reasoning_effort"] = self.reasoning_effort
                if hybrid_qwen and self.reasoning_effort.lower() == "none":
                    p["enable_thinking"] = False
            elif hybrid_qwen:
                # Hybrid Qwen3/Qwen4 models think by default, delaying the first command (#1811).
                p["enable_thinking"] = False
        return p

    @staticmethod
    def _has_reasoning_fields(payload: dict) -> bool:
        return any(k in payload for k in ("reasoning_effort", "think", "enable_thinking", "chat_template_kwargs"))

    @staticmethod
    def _is_reasoning_rejection(exc: ProviderError) -> bool:
        if exc.status not in (400, 422):
            return False
        low = str(exc).lower()
        return any(
            tok in low
            for tok in (
                "reasoning",
                "enable_thinking",
                "chat_template_kwargs",
                "think",
                "unknown field",
                "unknown parameter",
                "invalid parameter",
                "unrecognized",
                "unexpected",
                "extra_forbidden",
                "not supported",
                "unsupported",
                "不支持",
                "未知参数",
                "无效参数",
            )
        )

    def should_auto_detect_max_model_len(self) -> bool:
        """True only for local loopback OpenAI-compatible servers (zero extra WAN RTT on cloud APIs)."""
        if not self.base_url or self.vendor not in ("vllm", "lmstudio", "ollama", "openai-compatible"):
            return False
        try:
            return _is_loopback(urlsplit(self.base_url).hostname)
        except ValueError:
            return False

    async def detect_max_model_len(self, *, transport=None) -> int | None:
        """Best-effort query of `/models` for server-reported `max_model_len` (vLLM/SGLang)."""
        if not self.base_url:
            return None
        try:
            import httpx

            host = urlsplit(self.base_url).hostname
            async with httpx.AsyncClient(
                timeout=httpx.Timeout(2.0, connect=0.5),
                trust_env=not _is_loopback(host),
                transport=transport,
            ) as client:
                resp = await client.get(f"{self.base_url.rstrip('/')}/models", headers=self.headers())
            if resp.status_code >= 400:
                return None
            items = resp.json().get("data") or []
            for item in items:
                if isinstance(item, dict) and item.get("id") == self.model:
                    val = item.get("max_model_len")
                    if isinstance(val, int) and val > 0:
                        return val
            for item in items:
                if isinstance(item, dict) and isinstance(item.get("max_model_len"), int) and item["max_model_len"] > 0:
                    return int(item["max_model_len"])
        except Exception:
            return None
        return None

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
        reasoning_effort: str | None = None,
    ) -> AsyncIterator[str]:
        if not self.base_url:
            raise ProviderError(f"no base URL for {self.vendor}")
        planner = has_planner_tools(tools)
        for attempt in range(3):
            self.timing = StreamTiming(finished=False)
            body = self.payload(messages, images, max_tokens, reasoning_effort)
            if tools:
                body["tools"] = [{"type": "function", "function": vars(t)} for t in tools]
            if planner:
                body.update(tool_choice="required", parallel_tool_calls=False)
            name = arguments = ""
            call_id = None
            finished = False
            yielded = False
            try:
                async for ev in sse_json(
                    f"{self.base_url}/chat/completions",
                    headers=self.headers(),
                    payload=body,
                    timing=self.timing,
                    base_url=self.base_url,
                ):
                    if "error" in ev:
                        err = ev["error"]
                        raise ProviderError(
                            f"{self.vendor} error: {stream_error_text(err)}",
                            status=stream_status(err.get("code") if isinstance(err, dict) else None),
                        )
                    for choice in ev.get("choices") or []:
                        self.timing.mark_stop(choice.get("finish_reason"))
                        if choice.get("finish_reason") in ("length", "max_tokens"):
                            self.timing.truncated = True
                        delta = choice.get("delta") or {}
                        reasoning = delta.get("reasoning_content") or delta.get("reasoning")
                        if isinstance(reasoning, str) and reasoning:
                            self.timing.record_reasoning(reasoning)
                        if planner:
                            for part in delta.get("tool_calls") or []:
                                if finished or choice.get("index", 0) != 0 or part.get("index", 0) != 0:
                                    raise ProviderError("Unexpected additional planner call")
                                if part.get("id"):
                                    if call_id is not None and part["id"] != call_id:
                                        raise ProviderError("Unexpected additional planner call")
                                    call_id = part["id"]
                                fn = part.get("function") or {}
                                name += fn.get("name") or ""
                                arguments += fn.get("arguments") or ""
                                yielded = True
                                self.timing.mark_token()
                            if choice.get("finish_reason"):
                                finished = choice["finish_reason"] == "tool_calls"
                        else:
                            text = delta.get("content")
                            if text:
                                yielded = True
                                self.timing.mark_token()
                                yield text
                    usage = ev.get("usage")
                    if isinstance(usage, dict):
                        self.timing.input_tokens = usage.get("prompt_tokens")
                        self.timing.output_tokens = usage.get("completion_tokens")
                        prompt_details = usage.get("prompt_tokens_details")
                        cached = prompt_details.get("cached_tokens") if isinstance(prompt_details, dict) else None
                        if cached is None:
                            cached = usage.get("prompt_cache_hit_tokens")
                        if cached is None:
                            cached = usage.get("cache_read_input_tokens")
                        if isinstance(cached, int) and not isinstance(cached, bool) and cached >= 0:
                            self.timing.cached_tokens = cached
                        created = usage.get("cache_creation_input_tokens")
                        if isinstance(created, int) and not isinstance(created, bool) and created >= 0:
                            self.timing.cache_creation_tokens = created
                        cost = usage.get("cost")
                        if isinstance(cost, (int, float)) and not isinstance(cost, bool) and cost >= 0:
                            self.timing.cost_usd = float(cost)
                        details = usage.get("completion_tokens_details")
                        if isinstance(details, dict) and isinstance(details.get("reasoning_tokens"), int):
                            rt = details["reasoning_tokens"]
                            if not isinstance(rt, bool) and rt >= 0:
                                self.timing.reasoning_tokens = rt
                self.timing.mark_done()
                if planner:
                    yield commands([(name, arguments)], finished and not self.timing.truncated)
                return
            except ProviderError as exc:
                if (
                    attempt < 2
                    and not yielded
                    and self._has_reasoning_fields(body)
                    and self._is_reasoning_rejection(exc)
                ):
                    # Drop only the specifically rejected reasoning field when multiple
                    # reasoning knobs were sent, so e.g. DashScope rejecting
                    # `reasoning_effort` still keeps `enable_thinking=False`.
                    low = str(exc).lower()
                    has_effort = "reasoning_effort" in body
                    has_enable = "enable_thinking" in body
                    has_ctk = "chat_template_kwargs" in body
                    if has_ctk and ("chat_template_kwargs" in low or (not has_enable and "enable_thinking" in low)):
                        self._drop_chat_template_kwargs = True
                    elif has_effort and has_enable and "enable_thinking" in low and "reasoning" not in low:
                        self._drop_enable_thinking = True
                    elif (
                        has_effort
                        and (has_enable or has_ctk)
                        and "reasoning" in low
                        and "enable_thinking" not in low
                        and "chat_template_kwargs" not in low
                    ):
                        self._drop_reasoning_effort = True
                    else:
                        self._drop_reasoning = True
                    continue
                raise


def is_ollama(vendor: str, base_url: str) -> bool:
    """The `ollama:` spec, or any compatible spec at Ollama's port on this Mac."""
    if vendor == "ollama":
        return True
    try:
        parts = urlsplit(base_url)
        return parts.port == OLLAMA_PORT and _is_loopback(parts.hostname)
    except ValueError:
        return False


def create(model: str, config, vendor: str = "openai-compatible") -> OpenAICompatibleProvider:
    if vendor in {"qwen", "doubao"}:
        key_vendor = "dashscope" if vendor == "qwen" else vendor
        if not config.api_key(key_vendor):
            env_name = (config.key_envs.get(key_vendor) or [f"{key_vendor.upper()}_API_KEY"])[0]
            raise ProviderError(f"no API key for {vendor} (set {env_name})")
    else:
        key_vendor = vendor if vendor in config.key_envs else "openai-compatible"
    base_url = config.base_url(vendor)
    if (
        vendor == "qwen"
        and base_url == DEFAULT_BASE_URLS["qwen"]
        and not (os.environ.get("FREEFALL_QWEN_BASE_URL") or "").strip()
    ):
        # Honor an explicit HTTP(S) `dashscope` base_url override when `qwen` stays at its default.
        dashscope_raw = config.base_url_unchecked("dashscope")
        if dashscope_raw.lower().startswith(("http://", "https://")):
            base_url = config.base_url("dashscope")
    if base_url:
        check_base_url(vendor, base_url, allow_ws=False)
    think_off = is_ollama(vendor, base_url) and not config.ollama_think(model)
    return OpenAICompatibleProvider(
        model,
        config.api_key(key_vendor),
        base_url,
        vendor=vendor,
        think_off=think_off,
        reasoning_effort=config.reasoning_effort,
    )
