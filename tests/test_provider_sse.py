import asyncio

import httpx
import pytest

from freefall.providers import _http
from freefall.providers.anthropic import AnthropicProvider
from freefall.providers.base import Message, ProviderError
from freefall.providers.openai_compatible import OpenAICompatibleProvider


def collect(monkeypatch, body: str) -> list[str]:
    async def stream():
        transport = httpx.MockTransport(lambda _: httpx.Response(200, text=body))
        async with httpx.AsyncClient(transport=transport) as client:
            monkeypatch.setattr(_http, "client", lambda base_url: client)
            provider = OpenAICompatibleProvider("test", None, "https://example.invalid")
            return [s async for s in provider.stream([Message("user", "hello")])]

    return asyncio.run(stream())


def test_multiline_event_keeps_nested_data_and_ignores_comments(monkeypatch):
    body = (
        "event: message\r\n"
        'data: {"choices": [\r\n'
        ": keepalive\r\n"
        'data: {"delta": {"content": "hello"}}\r\n'
        "data:]}\r\n\r\n"
        "data: [DONE]\r\n\r\n"
        'data: {"choices": [{"delta": {"content": "ignored"}}]}\r\n\r\n'
    )
    assert collect(monkeypatch, body) == ["hello"]


def test_blank_line_discards_incomplete_event_and_eof_keeps_last_event(monkeypatch):
    body = 'data: {"choices":\n\ndata: {"choices":\ndata: [{"delta": {"content": "last"}}]}'
    assert collect(monkeypatch, body) == ["last"]


def test_single_line_events_without_blank_separators(monkeypatch):
    body = (
        'data: {"choices": [{"delta": {"content": "one"}}]}\n'
        'data: {"choices": [{"delta": {"content": "two"}}]}\n'
        "data: [DONE]\n"
    )
    assert collect(monkeypatch, body) == ["one", "two"]


def test_bad_line_does_not_hide_next_complete_object(monkeypatch):
    body = 'data: not-json\ndata: {"choices": [{"delta": {"content": "ok"}}]}\n\n'
    assert collect(monkeypatch, body) == ["ok"]


def test_event_that_never_ends_is_refused_instead_of_buffered(monkeypatch):
    """A server that opens one event and never closes it must not grow memory
    without limit: the stream is refused once that event passes the cap."""

    async def body():
        yield b'data: {"choices": [\n'
        for _ in range(1200):  # about 4.9 MB in one unterminated event
            yield b"data: " + b"x" * 4096 + b"\n"

    async def stream():
        transport = httpx.MockTransport(lambda _: httpx.Response(200, content=body()))
        async with httpx.AsyncClient(transport=transport) as client:
            monkeypatch.setattr(_http, "client", lambda base_url: client)
            provider = OpenAICompatibleProvider("test", None, "https://example.invalid")
            with pytest.raises(ProviderError, match="one streamed event"):
                [s async for s in provider.stream([Message("user", "hello")])]

    asyncio.run(stream())


def test_large_event_that_does_end_still_arrives(monkeypatch):
    """The cap is on one unterminated event, not on the size of a real answer."""
    text = "x" * (512 * 1024)
    body = 'data: {"choices": [{"delta": {"content": "' + text + '"}}]}\n\n'
    assert collect(monkeypatch, body) == [text]


def _event_at(cap: int, extra: int = 0) -> tuple[str, str]:
    """A two-line event whose buffered size is `cap + extra` UTF-8 bytes: each
    line plus the newline that ended it. The padding sits inside the JSON
    string, because `_sse_data` strips a line's outer whitespace."""
    head = '{"choices": [{"delta":'
    prefix, suffix = '{"content": "', 'hi"}}]}'
    pad = cap + extra - (len(head) + 1) - (len(prefix) + len(suffix) + 1)
    assert pad >= 0, "the cap is too small for this event"
    tail = prefix + "x" * pad + suffix
    return f"data: {head}\ndata: {tail}\n\n", "x" * pad + "hi"


AFTER = 'data: {"choices": [{"delta": {"content": "after"}}]}\n\n'


def test_an_event_exactly_at_the_cap_is_kept_and_the_stream_goes_on(monkeypatch):
    monkeypatch.setattr(_http, "MAX_EVENT_BYTES", 64)
    body, content = _event_at(64)
    assert collect(monkeypatch, body + AFTER) == [content, "after"]


def test_an_event_one_byte_over_the_cap_is_refused(monkeypatch):
    monkeypatch.setattr(_http, "MAX_EVENT_BYTES", 64)
    body, _ = _event_at(64, extra=1)
    with pytest.raises(ProviderError, match="one streamed event"):
        collect(monkeypatch, body + AFTER)


def test_the_first_line_of_an_event_counts_toward_the_cap(monkeypatch):
    """A single line can be the whole event: a first fragment over the cap is
    refused there and then, not when a second line happens to arrive."""
    monkeypatch.setattr(_http, "MAX_EVENT_BYTES", 64)
    body = 'data: {"a": ' + "1" * 200 + "\n"
    with pytest.raises(ProviderError, match="one streamed event"):
        collect(monkeypatch, body)


def test_the_cap_counts_utf8_bytes_not_characters(monkeypatch):
    """16 four-byte characters are 64 bytes on their own, over a 64-byte cap
    even though the line is only 16 characters long."""
    monkeypatch.setattr(_http, "MAX_EVENT_BYTES", 64)
    body = 'data: {"a": "' + "\U0001f600" * 16 + '", ' + "\n"
    with pytest.raises(ProviderError, match="one streamed event"):
        collect(monkeypatch, body)


def test_multiline_event_split_inside_string_preserves_newlines_and_spaces(monkeypatch):
    body = 'data: {"choices": [{"delta": {"content": "first \ndata: \ndata:   third"}}]}\n\ndata: [DONE]\n\n'
    assert collect(monkeypatch, body) == ["first \n\n  third"]


def test_multiline_event_split_mid_key_keyword_or_number(monkeypatch):
    body = (
        'data: {"choi\n'
        'data: ces": [{"delta": {"content": "ok"}, "flag": tr\n'
        'data: ue, "score": -\n'
        "data: 0.5}]}\n\n"
        "data: [DONE]\n\n"
    )
    assert collect(monkeypatch, body) == ["ok"]


def test_consecutive_multiline_events_without_blank_separators(monkeypatch):
    body = (
        "data: {\n"
        'data:   "choices": [{"delta": {"content": "one"}}]\n'
        "data: }\n"
        "data: {\n"
        'data:   "choices": [{"delta": {"content": "two"}}]\n'
        "data: }\n"
        "data: [DONE]\n"
    )
    assert collect(monkeypatch, body) == ["one", "two"]


def test_unseparated_incomplete_fragment_does_not_swallow_next_object(monkeypatch):
    body = 'data: {"broken": 1\ndata: {"choices": [{"delta": {"content": "recovered"}}]}\n\n'
    assert collect(monkeypatch, body) == ["recovered"]


def test_multiline_terminal_event_completes_immediately_on_held_open_stream(monkeypatch):
    class HeldOpenStream(httpx.AsyncByteStream):
        async def __aiter__(self):
            yield b'data: {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "click 10 20\\n"}}\n\n'
            yield b"data: {\n"
            yield b'data:   "type": "message_stop"\n'
            yield b"data: }\n"
            await asyncio.sleep(5.0)

    async def run():
        transport = httpx.MockTransport(lambda _: httpx.Response(200, stream=HeldOpenStream()))
        async with httpx.AsyncClient(transport=transport) as client:
            monkeypatch.setattr(_http, "client", lambda base_url="": client)
            provider = AnthropicProvider("claude-haiku-5-5", "fake-key", "https://example.invalid")
            async with asyncio.timeout(0.5):
                return [s async for s in provider.stream([Message("user", "hi")])]

    assert asyncio.run(run()) == ["click 10 20\n"]
