"""Small shared HTTP helpers for adapters (httpx only, no vendor SDKs)."""

from __future__ import annotations

import asyncio
import contextlib
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from importlib.util import find_spec
import json
import math
import re
import time
import weakref
from typing import Any, AsyncIterator

import httpx

from ..config import _is_loopback
from ..redact import redact_provider_text
from ..system_proxy import async_client
from .base import ProviderError, StreamTiming

DEFAULT_TIMEOUT = httpx.Timeout(connect=10.0, read=60.0, write=30.0, pool=10.0)
LOCAL_TIMEOUT = httpx.Timeout(connect=5.0, read=60.0, write=30.0, pool=10.0)
LIMITS = httpx.Limits(max_connections=100, max_keepalive_connections=20)
USER_AGENT = "freefall/0.1"
# One SSE event is buffered until the blank line that ends it. A server that
# opens an event and never ends it would otherwise grow this process's memory
# for as long as it keeps sending, so one event past this size is refused. The
# size is UTF-8 bytes, counted from the event's first line: one character can be
# four bytes, and the cap bounds memory rather than characters.
MAX_EVENT_BYTES = 4 * 1024 * 1024
PRECONNECT_TIMEOUT_S = 5.0
# A reply is complete at its last event ([DONE], message_stop), but the
# server still has to end the response, and a connection is only kept for
# the next request when its response was read to that end. The end follows
# the last event at once. A server that holds it back is waited for this
# long, once, then left alone for REPLY_END_RETRY_S.
REPLY_END_S = 0.25
REPLY_END_RETRY_S = 60.0
_no_reply_end: dict[str, float] = {}  # origin -> monotonic time until which its replies are not read to the end

# base URL -> (event loop, pooled client). An httpx.AsyncClient belongs to
# the loop that first used it (its pool holds loop-owned sockets and locks),
# so a client from a finished loop must never be handed to the next one: the
# CLI runs several asyncio.run() blocks in one process.
_clients: dict[str, tuple[asyncio.AbstractEventLoop, httpx.AsyncClient]] = {}


def _origin(url: str) -> str:
    """Keep local and remote pools separate without caching paths or query strings."""
    target = httpx.URL(url)
    return f"{target.scheme}://{target.netloc.decode('ascii')}"


def timeout_for(base_url: str) -> httpx.Timeout:
    return LOCAL_TIMEOUT if base_url and _is_loopback(httpx.URL(base_url).host) else DEFAULT_TIMEOUT


def client(base_url: str = "") -> httpx.AsyncClient:
    """One pooled client per base URL and event loop so TLS sessions are reused."""
    loop = asyncio.get_running_loop()
    entry = _clients.get(base_url)
    if entry is None or entry[0] is not loop or entry[1].is_closed:
        # Match doctor: a local model should not require NO_PROXY to be reachable.
        options = dict(
            timeout=timeout_for(base_url),
            headers={"user-agent": USER_AGENT},
            limits=LIMITS,
            http2=find_spec("h2") is not None,
        )
        if _is_loopback(httpx.URL(base_url).host):
            c = httpx.AsyncClient(trust_env=False, **options)
        else:
            c = async_client(**options)
        _count_calls(c)
        _clients[base_url] = (loop, c)
    else:
        c = entry[1]
    return c


# How a call ends on a connection that died without a word. A failed connect
# is not here: it was already a new connection, so the pool is not to blame.
DEAD_CONNECTION = (httpx.ReadTimeout, httpx.WriteTimeout, httpx.ReadError, httpx.WriteError)

# client -> the calls running on it, so that a retired one is closed after the last.
_running: weakref.WeakKeyDictionary[httpx.AsyncClient, int] = weakref.WeakKeyDictionary()


class _Body(httpx.AsyncByteStream):
    """A streamed reply's body; closing it ends the call."""

    def __init__(self, body: Any, c: httpx.AsyncClient):
        self.body, self.client = body, c

    def __aiter__(self) -> AsyncIterator[bytes]:
        return self.body.__aiter__()

    async def aclose(self) -> None:
        try:
            await self.body.aclose()
        finally:
            await _ended(self.client)


def _count_calls(c: httpx.AsyncClient) -> None:
    """Every httpx call goes through `send`; a streamed one runs until its body is closed."""
    ref = weakref.ref(c)  # not `c`: a dropped client is freed at once, without a cycle

    async def counted(request: httpx.Request, **kw: Any) -> httpx.Response:
        c = ref()
        assert c is not None  # its caller holds it
        _running[c] = _running.get(c, 0) + 1
        try:
            resp = await type(c).send(c, request, **kw)
        except BaseException:
            await _ended(c)
            raise
        if resp.is_closed:
            await _ended(c)
        else:
            resp.stream = _Body(resp.stream, c)
        return resp

    c.send = counted  # type: ignore[method-assign]


async def _ended(c: httpx.AsyncClient) -> None:
    _running[c] -= 1
    await _close_if_unused(c)


async def _close_if_unused(c: httpx.AsyncClient) -> None:
    if not _running.get(c) and all(known is not c for _, known in _clients.values()):
        with contextlib.suppress(Exception):  # never in place of the call's own reply or error
            await c.aclose()


async def retire(c: httpx.AsyncClient) -> None:
    """After DEAD_CONNECTION on `c`: the next call gets a new client. A
    network change or sleep kills every pooled connection without a word, and
    each one taken from the pool would cost another full read timeout. Calls
    still running on `c` go on; it is closed when the last one ends."""
    for key in [k for k, (_, known) in _clients.items() if known is c]:
        del _clients[key]
    await _close_if_unused(c)


async def preconnect(base_url: str) -> None:
    """Open the pooled connection to a remote host before a request needs it,
    or keep an open one from expiring (httpx drops an idle one after 5 s).
    Sends a bare HEAD for "/": no key, no path, nothing about the user. A
    failure changes nothing: the request itself connects and reports it."""
    target = httpx.URL(base_url)
    if target.scheme != "https" or _is_loopback(target.host):
        return
    try:
        await client(base_url).head(f"{_origin(base_url)}/", timeout=PRECONNECT_TIMEOUT_S)
    except httpx.HTTPError:
        pass


async def aclose_all() -> None:
    """Close this loop's pooled clients. Clients from another loop cannot be
    closed safely from here; they are dropped and reclaimed by the GC."""
    loop = asyncio.get_running_loop()
    for key in [k for k, (owner, _) in _clients.items() if owner is loop]:
        await _clients.pop(key)[1].aclose()


def _safe_error_text(body: bytes, limit: int = 400) -> str:
    """Error message only, with credentials scrubbed. Drops account ids and
    other echoed fields; keeps the error code when the body has one."""
    text = body.decode("utf-8", "replace")
    try:
        data = json.loads(text)
        err = data.get("error", data) if isinstance(data, dict) else data
        if isinstance(err, list) and err and isinstance(err[0], dict):
            err = err[0].get("error", err[0])
        if isinstance(err, dict):
            text = str(err.get("message") or err.get("type") or err.get("status") or err)
            code = err.get("code") or err.get("status")
            if isinstance(code, (str, int)) and str(code) not in text:
                # After the message, not before: "invalid_api_key: Incorrect..."
                # reads to redact() as "api_key: <value>" and loses a word.
                text = f"{text} ({code})"
        else:
            text = str(err)
    except (ValueError, AttributeError):
        pass
    # Scrub before cutting, so a key is never left half-visible at the limit.
    return redact_provider_text(text)[:limit]


async def read_to_end(rest: AsyncIterator[Any], url: str | httpx.URL) -> None:
    """Call after the last event of a reply, with what is left to iterate.

    Stopping there left the response unread, so the connection was closed
    and every planner turn opened a new one: a TCP and a TLS handshake
    before each request. Reading the rest (the end of the response, nothing
    more) keeps the connection for the next turn. HTTPS only: without a TLS
    handshake a new connection costs next to nothing, so a local server is
    read exactly as before. The reply is already complete, so nothing here
    fails or holds it: see REPLY_END_S."""
    target = httpx.URL(url)
    if target.scheme != "https":
        return
    origin = _origin(str(target))
    if _no_reply_end.get(origin, 0.0) > time.monotonic():
        return
    try:
        async with asyncio.timeout(REPLY_END_S):
            async for _ in rest:
                pass
    except TimeoutError:
        _no_reply_end[origin] = time.monotonic() + REPLY_END_RETRY_S
    except Exception:
        pass  # a connection that broke after the last event is simply not reused


async def _sse_data(resp: httpx.Response, timing: StreamTiming | None = None) -> AsyncIterator[str | None]:
    """Mark event boundaries with None, including a missing final blank line."""
    first_line = True
    done = False
    in_event = False
    lines = resp.aiter_lines()
    async for line in lines:
        if first_line:
            line = line.removeprefix("\ufeff")
            first_line = False
        if not line:
            in_event = False
            yield None
        elif line.startswith("data:"):
            # SSE strips at most one space after `data:`; keep indentation,
            # trailing spaces and blank lines inside a multi-line event.
            data = line[5:].removeprefix(" ")
            stripped = data.strip()
            if not stripped:
                if in_event:
                    yield data
                continue
            if stripped == "[DONE]":
                done = True
                in_event = False
                yield None
                await read_to_end(lines, resp.url)
                break
            in_event = True
            yield data
    yield None
    # After the last event: it may still bring the stop reason (#1970).
    if done and timing:
        timing.mark_end()


_UNPARSED = object()
_PARTIAL_NUM = re.compile(r"^-?(?:0|[1-9]\d*)(?:\.\d*)?(?:[eE][+-]?\d*)?$")
_NUM_TAILS = ("-", ".", "e", "E", "e+", "e-", "E+", "E-")


def _incomplete_json_object(raw: str, exc: json.JSONDecodeError) -> bool:
    """True when `raw` is a truncated JSON object prefix that later `data:` lines can finish."""
    if not raw.lstrip().startswith("{"):
        return False
    if exc.pos == len(raw) or exc.msg.startswith("Unterminated string"):
        return True
    tail = raw[exc.pos :]
    return (
        any(kw.startswith(tail) for kw in ("true", "false", "null"))
        or tail in _NUM_TAILS
        or bool(_PARTIAL_NUM.match(tail))
    )


def _parse_sse_lines(parts: list[str]) -> tuple[Any, bool]:
    """(parsed JSON value or _UNPARSED, whether more `data:` lines could complete an object)."""
    joined_nl = "\n".join(parts)
    try:
        return json.loads(joined_nl, strict=len(parts) == 1), False
    except json.JSONDecodeError as exc_nl:
        can_continue = _incomplete_json_object(joined_nl, exc_nl)
    if len(parts) > 1:
        # Some proxies wrap a long single-line JSON event across `data:` lines mid-token.
        joined_cat = "".join(parts)
        try:
            return json.loads(joined_cat), False
        except json.JSONDecodeError as exc_cat:
            can_continue = can_continue or _incomplete_json_object(joined_cat, exc_cat)
    return _UNPARSED, can_continue


async def sse_json(
    url: str,
    *,
    headers: dict[str, str],
    payload: dict[str, Any],
    timing: StreamTiming | None = None,
    base_url: str = "",
) -> AsyncIterator[dict[str, Any]]:
    """POST `payload` and yield each SSE `data:` JSON object as it arrives."""
    c = client(base_url or _origin(url))
    try:
        resp = await c.send(c.build_request("POST", url, headers=headers, json=payload), stream=True)
    except DEAD_CONNECTION:
        await retire(c)
        raise
    try:
        if timing:
            timing.mark_headers()
        if resp.status_code >= 400:
            body = await resp.aread()
            raise ProviderError(
                f"HTTP {resp.status_code} from {httpx.URL(url).host}: {_safe_error_text(body)}",
                status=resp.status_code,
                retry_after=_parse_retry_after(resp.headers.get("retry-after")),
            )
        pending: list[str] = []
        pending_bytes = 0
        event_bytes = 0

        def check_size(fragment: str) -> int:
            """UTF-8 byte length of `fragment` plus its newline; refuse past MAX_EVENT_BYTES."""
            size = len(fragment.encode("utf-8", "surrogatepass")) + 1
            if max(pending_bytes, event_bytes) + size > MAX_EVENT_BYTES:
                raise ProviderError(
                    f"{httpx.URL(url).host}: one streamed event passed "
                    f"{MAX_EVENT_BYTES // 2**20} MB without ending, so the stream was refused"
                )
            return size

        def buffer(fragment: str) -> None:
            nonlocal pending_bytes, event_bytes
            size = check_size(fragment)
            pending_bytes += size
            event_bytes += size
            pending.append(fragment)

        async for data in _sse_data(resp, timing):
            if data is None:
                pending.clear()
                pending_bytes = 0
                event_bytes = 0
                continue
            if pending:
                check_size(data)
                candidate = [*pending, data]
            else:
                candidate = [data]
            event, can_continue = _parse_sse_lines(candidate)
            if event is _UNPARSED:
                if can_continue:
                    buffer(data)
                    continue
                if not pending:
                    event_bytes += check_size(data)
                    continue
                # An unseparated broken fragment may have ended before a new object started.
                event, can_continue = _parse_sse_lines([data])
                if event is _UNPARSED:
                    if can_continue:
                        pending.clear()
                        pending_bytes = 0
                        buffer(data)
                    else:
                        event_bytes += check_size(data)
                    continue
                pending.clear()
                pending_bytes = 0
                event_bytes = 0
            else:
                pending.clear()
                pending_bytes = 0
                event_bytes = 0
            if isinstance(event, dict):
                yield event
    except DEAD_CONNECTION:
        await retire(c)
        raise
    finally:
        await resp.aclose()


def _parse_retry_after(value: str | None) -> float | None:
    if not value:
        return None
    raw = value.strip()
    if not raw:
        return None
    try:
        secs = float(raw)
    except ValueError:
        try:
            dt = parsedate_to_datetime(raw)
        except (TypeError, ValueError, IndexError):
            return None
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        delta = (dt - datetime.now(timezone.utc)).total_seconds()
        return max(0.0, delta) if math.isfinite(delta) else None
    return secs if math.isfinite(secs) and secs >= 0 else None


async def post_json(
    url: str, *, headers: dict[str, str], payload: dict[str, Any], base_url: str = "", timeout: float | None = None
) -> dict[str, Any]:
    c = client(base_url or _origin(url))
    resp = await c.post(url, headers=headers, json=payload, timeout=timeout or DEFAULT_TIMEOUT)
    if resp.status_code >= 400:
        raise ProviderError(
            f"HTTP {resp.status_code} from {httpx.URL(url).host}: {_safe_error_text(resp.content)}",
            status=resp.status_code,
            retry_after=_parse_retry_after(resp.headers.get("retry-after")),
        )
    try:
        data = resp.json()
    except (ValueError, UnicodeDecodeError):
        kind = (resp.headers.get("content-type", "").split(";")[0].strip() or "no content type")[:80]
        raise ProviderError(
            f"HTTP {resp.status_code} from {httpx.URL(url).host}: reply was not valid JSON (reply type {kind})",
            status=resp.status_code,
        ) from None
    if not isinstance(data, dict):
        raise ProviderError(f"unexpected response from {httpx.URL(url).host}", status=resp.status_code)
    return data
