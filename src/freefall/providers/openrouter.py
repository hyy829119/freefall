"""OpenRouter: one key, most models. Any model id OpenRouter lists works,
e.g. openrouter:google/gemini-3.1-flash-lite or openrouter:qwen/qwen2.5-vl-72b-instruct."""

from __future__ import annotations

from typing import Sequence

from .anthropic import EPHEMERAL_CACHE, MAX_CACHE_BREAKPOINTS
from .base import Frame, Message, ProviderError
from .openai_compatible import OpenAICompatibleProvider


def _apply_anthropic_cache_control(messages: list[dict]) -> None:
    """Attach Anthropic ephemeral cache_control breakpoints (max 4) to the
    system prompt and penultimate user turn on OpenRouter Anthropic routes."""
    breakpoints = 0
    for msg in messages:
        if msg.get("role") != "system" or breakpoints >= MAX_CACHE_BREAKPOINTS:
            continue
        content = msg.get("content")
        if isinstance(content, str) and content:
            msg["content"] = [{"type": "text", "text": content, "cache_control": dict(EPHEMERAL_CACHE)}]
            breakpoints += 1
        elif isinstance(content, list):
            for block in reversed(content):
                if isinstance(block, dict) and block.get("text"):
                    block["cache_control"] = dict(EPHEMERAL_CACHE)
                    breakpoints += 1
                    break
    user_indices = [i for i, msg in enumerate(messages) if msg.get("role") == "user"]
    if len(user_indices) >= 2 and breakpoints < MAX_CACHE_BREAKPOINTS:
        target = messages[user_indices[-2]]
        content = target.get("content")
        if isinstance(content, str) and content:
            target["content"] = [{"type": "text", "text": content, "cache_control": dict(EPHEMERAL_CACHE)}]
        elif isinstance(content, list):
            for block in reversed(content):
                if isinstance(block, dict) and (block.get("type") != "text" or block.get("text")):
                    block["cache_control"] = dict(EPHEMERAL_CACHE)
                    break


class OpenRouterProvider(OpenAICompatibleProvider):
    vendor = "openrouter"

    def headers(self) -> dict[str, str]:
        if not self._key:
            raise ProviderError("no OpenRouter API key (set OPENROUTER_API_KEY)")
        h = super().headers()
        h["x-title"] = "Freefall"
        return h

    def payload(
        self, messages: list[Message], images: Sequence[Frame], max_tokens: int, reasoning_effort: str | None = None
    ) -> dict:
        # OpenRouter never sends reasoning_effort; keep reasoning disabled explicitly.
        p = super().payload(messages, images, max_tokens)
        # Keep latency low: no reasoning tokens unless the model requires them.
        p["reasoning"] = {"enabled": False}
        p["usage"] = {"include": True}
        route = self.model.lower()
        if route.startswith("openai/") and self.prompt_cache_key:
            p["prompt_cache_key"] = self.prompt_cache_key
        elif route.startswith("anthropic/"):
            _apply_anthropic_cache_control(p["messages"])
        return p


async def list_models(base_url: str = "https://openrouter.ai/api/v1") -> list[dict]:
    """Public model list (no key needed)."""
    from ._http import _safe_error_text, client

    url = f"{base_url}/models"
    resp = await client(base_url).get(url)
    if resp.status_code >= 400:
        raise ProviderError(f"HTTP {resp.status_code} from openrouter: {_safe_error_text(resp.content)}")
    try:
        data = resp.json()
    except ValueError:
        raise ProviderError("invalid JSON from openrouter") from None
    if not isinstance(data, dict):
        raise ProviderError("unexpected response from openrouter")
    models = data.get("data", [])
    return models if isinstance(models, list) else []


def create(model: str, config) -> OpenRouterProvider:
    return OpenRouterProvider(model, config.api_key("openrouter"), config.base_url("openrouter"))
