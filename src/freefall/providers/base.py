"""Provider contract shared by every model adapter.

A provider streams plain text. The brain parses complete command lines out of
that text while the model is still writing, so adapters must yield text
deltas as soon as they arrive and never buffer the whole reply.

Adapter conventions (all providers, including the OpenAI ones):

- Module exposes `create(model: str, config) -> Provider`. `config` is an
  `freefall.config.Config`; use `config.api_key(vendor)` and
  `config.base_url(vendor)` instead of reading env vars directly.
- Set `self.timing` (a `StreamTiming`) at the start of every `stream()` call so
  the brain can split transport time from inference time. Optional: the brain
  falls back to first-token time if it is missing.
- Use httpx directly. No vendor SDKs.
- Never log or raise with the API key in the message.
- An adapter that can see the same text twice (a retried turn, a reconnect
  that resends, a tool call delivered again) yields `Delta`s: text with its
  position in the reply and the attempt it belongs to. The brain then runs
  each line once (`brain/stream_guard.py`). Plain `str` deltas are taken as
  they come.
"""

from __future__ import annotations

import hashlib
import math
import os
import re
import time
from dataclasses import dataclass, field
from typing import AsyncIterator, Protocol, Sequence, runtime_checkable

from ..types import Frame, Message, ToolSpec

__all__ = [
    "Frame",
    "Message",
    "ToolSpec",
    "Provider",
    "StreamTiming",
    "ProviderError",
    "Delta",
    "prompt_cache_key",
]


def prompt_cache_key(seed: str | None = None) -> str:
    """Stable, opaque KV-cache routing key (<= 64 ASCII chars, zero PII/secrets).

    When `seed` (such as a session id) is supplied, returns a deterministic
    SHA-256 digest prefixed with `ff-`; otherwise generates a random key for
    one provider instance so multi-turn calls share a cache shard without ever
    emitting raw session identifiers or user data.
    """
    raw = seed.encode("utf-8") if seed else os.urandom(16)
    return "ff-" + hashlib.sha256(raw).hexdigest()[:32]


class Delta(str):
    """A text delta that says where it belongs: `offset` is its position in
    the reply's text for this `attempt`. A provider that starts the reply over
    (a retried turn, a reconnect that resends) counts `attempt` up and starts
    again at offset 0. The text is the str itself."""

    offset: int
    attempt: int

    def __new__(cls, text: str, offset: int, attempt: int = 0) -> Delta:
        d = super().__new__(cls, text)
        d.offset = offset
        d.attempt = attempt
        return d


class ProviderError(RuntimeError):
    """Raised for HTTP or protocol errors. The message is scrubbed of
    configured keys and token shapes (`freefall.redact`) as a backstop;
    adapters should still never put a key in it."""

    def __init__(self, *args: object, status: int | None = None, retry_after: float | None = None) -> None:
        from ..redact import redact

        super().__init__(*(redact(a) if isinstance(a, str) else a for a in args))
        self.status = status
        self.retry_after = retry_after


# A model blip: the server was busy or failed, or the connection did. Planning
# the same turn once more usually works (fix for "a single network error ends
# the task"). Anything else (a refused key, a bad request, a missing model) is
# not retried. 529 is Anthropic's "overloaded".
BLIP_STATUS = frozenset({429, 500, 502, 503, 504, 529})
BLIP_WAIT_S = 1.0
BLIP_MAX_WAIT_S = 5.0
_HTTP_STATUS = re.compile(r"\bHTTP (\d{3})\b")


def _chain(exc: BaseException):
    seen: set[int] = set()
    cur: BaseException | None = exc
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        yield cur
        cur = cur.__cause__ if cur.__cause__ is not None else cur.__context__


def _status(e: BaseException) -> int | None:
    status = getattr(e, "status", None)
    if isinstance(status, int):
        return status
    if isinstance(e, ProviderError) and (m := _HTTP_STATUS.search(str(e))):
        return int(m.group(1))
    return None


def certificate_failure(exc: BaseException) -> bool:
    """Check the whole chain before treating an HTTP wrapper as transient."""
    import ssl

    import httpx

    for e in _chain(exc):
        if isinstance(e, ssl.SSLCertVerificationError):
            return True
        if isinstance(e, ssl.SSLError) and getattr(e, "reason", None) == "CERTIFICATE_VERIFY_FAILED":
            return True
        # Some transports retain only OpenSSL's error marker.
        if isinstance(e, (ssl.SSLError, httpx.TransportError)) and "[SSL: CERTIFICATE_VERIFY_FAILED]" in str(e):
            return True
    return False


def _network(e: BaseException) -> bool:
    # Timeouts (connect, read, write, pool), a refused or failed connection,
    # and a stream the server dropped part way. Imported here: the safety
    # gate imports this module, and the parity fixture generators import the
    # gate with the standard library only.
    import ssl

    import httpx

    # A dropped TLS stream or a bad record can reach the planner before
    # httpx wraps it. Certificate and protocol errors need a configuration fix.
    if isinstance(e, ssl.SSLError):
        reason = getattr(e, "reason", None)
        return (
            isinstance(e, ssl.SSLEOFError)
            or reason == "SSLV3_ALERT_BAD_RECORD_MAC"
            or (not reason and "[SSL: SSLV3_ALERT_BAD_RECORD_MAC]" in str(e))
        )
    return isinstance(
        e,
        (
            TimeoutError,
            httpx.TimeoutException,
            httpx.ConnectError,
            httpx.ReadError,
            httpx.CloseError,
            httpx.RemoteProtocolError,
        ),
    )


# The message the Anthropic adapter raises for an SSE error event.
_ANTHROPIC_OVERLOADED = "Anthropic error: overloaded_error"


def _overloaded(e: BaseException) -> bool:
    # Anthropic can also say it is overloaded inside a stream that began with
    # HTTP 200: an SSE error event of type overloaded_error, which the adapter
    # raises with no status. Only that exact error: not a rate_limit_error or
    # api_error event, not an HTTP error whose body names it (its status
    # decides), and not another provider's 4xx event whose message quotes it
    # (a relay can pass an Anthropic body through).
    return isinstance(e, ProviderError) and _status(e) is None and str(e) == _ANTHROPIC_OVERLOADED


def stream_status(code: object) -> int | None:
    """The status for an error event inside a stream that began with HTTP 200
    (Gemini, Chat Completions servers such as OpenRouter): its numeric code,
    only when that is a busy server's, a 5xx in BLIP_STATUS or 529. A 4xx, a
    missing or a non-numeric code gives None, so the event stays unretried."""
    return code if type(code) is int and code >= 500 and code in BLIP_STATUS else None


def blip_delay(exc: BaseException) -> float | None:
    """Seconds to wait before planning the turn once more, or None when the
    failure is not a blip. Certificate verification failures are never
    retried, even when wrapped by HTTPX. Retry-After is capped at BLIP_MAX_WAIT_S."""
    if certificate_failure(exc):
        return None
    for e in _chain(exc):
        if _status(e) in BLIP_STATUS:
            wait = getattr(e, "retry_after", None)
            if isinstance(wait, (int, float)) and not isinstance(wait, bool) and math.isfinite(wait) and wait >= 0:
                return min(BLIP_MAX_WAIT_S, float(wait))
            return BLIP_WAIT_S
        if _network(e) or _overloaded(e):
            return BLIP_WAIT_S
    return None


def next_step(exc: BaseException) -> str | None:
    """What the user can do about a failed model call, in one sentence."""
    if certificate_failure(exc):
        return "Check the model server's TLS certificate and the trust settings for your connection."
    for e in _chain(exc):
        status = _status(e)
        if status in (401, 403):
            return "Re-enter the key in Settings > Models (or check the key variable for the command line)."
        if status == 429:
            return "Wait a minute or pick another model."
        if status in BLIP_STATUS or _overloaded(e):
            return "Try again in a minute or pick another model."
        if _network(e):
            return "Check your connection or proxy, then try again."
    return None


def unreadable_reply(exc: BaseException) -> bool:
    """The model server ended the stream because it could not parse the
    model's own reply (public #1060): Ollama runs its Qwen tool-call parser
    over every reply, even with no tools sent, and a line that looks like
    `<tool_call>` XML ends the stream with an error event such as "XML syntax
    error on line 3: unexpected EOF" ("qwen tool call parsing failed" in its
    log). The request itself was fine, so planning the turn once more can
    work. Any other provider error is not this."""
    if not isinstance(exc, ProviderError):
        return False
    text = str(exc).lower()
    return "xml syntax error" in text or "tool call parsing failed" in text


# Stop reasons of a reply the model finished: Chat Completions finish_reason
# and Gemini finishReason. The token limit ("length", "MAX_TOKENS") is reported
# as `truncated` instead; any other reason means the reply was cut short (#1970).
FINISHED_REASONS = frozenset({"stop", "tool_calls", "function_call", "STOP"})
# Stop reasons of a reply that failed for a technical reason: writing the same
# line again is fine, as after a dropped stream. Every other reason counts as
# the service stopping the reply because of its content (content_filter,
# SAFETY, RECITATION, unknown): the model is not asked for it again.
FAILED_REASONS = frozenset({"insufficient_system_resource", "error"})


@dataclass
class StreamTiming:
    """Wall-clock marks (time.monotonic seconds) for one streamed request."""

    request_start: float = field(default_factory=time.monotonic)
    headers_at: float | None = None  # response headers received (transport done)
    first_token_at: float | None = None  # first non-empty text delta
    done_at: float | None = None
    input_tokens: int | None = None
    output_tokens: int | None = None
    cached_tokens: int | None = None
    cache_creation_tokens: int | None = None
    cost_usd: float | None = None
    reasoning_tokens: int | None = None
    reasoning_chars: int = 0
    reasoning_tail: str = ""
    # True when the reply stopped at the output token limit mid-line: the
    # parser's leftover buffer is a different command from what the model
    # meant, so the brain drops it instead of flushing.
    truncated: bool = False
    # Whether the reply ended normally (#1970): its stop event arrived with a
    # normal reason (FINISHED_REASONS), or `[DONE]` arrived with no stop reason.
    # None: adapter does not track it; False: stream closed early or stopped for
    # content filter / technical error, so an unfinished acting last line does not run.
    finished: bool | None = None
    stop_reason: str | None = None

    def mark_stop(self, reason: object) -> None:
        if isinstance(reason, str) and reason:
            self.stop_reason = reason
            if reason in FINISHED_REASONS:
                self.finished = True

    def mark_end(self) -> None:
        """The stream sent its own end marker (`[DONE]`)."""
        if self.finished is False and self.stop_reason is None:
            self.finished = True

    @property
    def may_resend(self) -> bool:
        """May the model be asked to write its unfinished last line again?"""
        return self.stop_reason is None or self.stop_reason in FAILED_REASONS

    def mark_headers(self) -> None:
        if self.headers_at is None:
            self.headers_at = time.monotonic()

    def mark_token(self) -> None:
        if self.first_token_at is None:
            self.first_token_at = time.monotonic()

    def record_reasoning(self, chunk: str, *, max_tail: int = 2_500) -> None:
        """Accumulate reasoning length and keep the last `max_tail` chars for empty-reply rescue."""
        if not chunk:
            return
        self.reasoning_chars += len(chunk)
        combined = self.reasoning_tail + chunk
        self.reasoning_tail = combined[-max_tail:] if len(combined) > max_tail else combined

    def mark_done(self) -> None:
        self.done_at = time.monotonic()


@runtime_checkable
class Provider(Protocol):
    name: str  # "openai:gpt-6.1-terra"
    supports_images: bool
    supports_audio_in: bool

    def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
        reasoning_effort: str | None = None,
    ) -> AsyncIterator[str]:
        """Yield text deltas. Implemented as `async def ... yield`.

        `reasoning_effort` is an optional per-call override (adaptive
        reasoning, brain/loop.py): providers that cannot honour it ignore
        it; the brain only passes it to adapters whose signature accepts it."""
        ...
