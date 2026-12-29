"""After a network change or sleep every pooled connection can be dead without
a word: the call waits for its read timeout. The one retry must then open a new
connection, not wait on the next dead one. Offline: a loopback server that goes
silent on the connections it is told to, before its reply or in the middle of it."""

import asyncio
import contextlib
import gc
import weakref

import httpx
import pytest

from freefall.config import Config
from freefall.providers import _http, get_provider
from freefall.providers.base import Message, ProviderError, blip_delay

EVENT = b'data: {"type":"response.completed","response":{}}\n\n'
OK = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: %d\r\n\r\n" % len(EVENT) + EVENT
BUSY = b"HTTP/1.1 503 Busy\r\ncontent-length: 0\r\n\r\n"


class Server:
    """Numbers its connections; those up to `dead` read requests and never answer."""

    def __init__(self):
        self.conns = self.dead = 0
        self.open: set[int] = set()  # connections the client has not closed
        self.headers_first = False  # the dead ones send headers, then nothing
        self.answered: list[int] = []  # the connection of each answered request
        self.resume = asyncio.Event()  # lets a /slow stream finish

    async def __call__(self, r, w):
        self.conns += 1
        mine = self.conns
        self.open.add(mine)
        with contextlib.suppress(asyncio.IncompleteReadError, ConnectionError):
            while True:
                head = await r.readuntil(b"\r\n\r\n")
                size = next(ln for ln in head.lower().split(b"\r\n") if ln.startswith(b"content-length"))
                await r.readexactly(int(size.split(b":")[1]))
                if b"/slow" in head:
                    w.write(OK[:-3])
                    await w.drain()
                    await self.resume.wait()
                    w.write(OK[-3:])
                elif mine <= self.dead:
                    if self.headers_first:
                        w.write(OK[: -len(EVENT)])
                        await w.drain()
                    continue
                else:
                    w.write(BUSY if b"/busy" in head else OK)
                self.answered.append(mine)
                await w.drain()
        self.open.discard(mine)
        w.close()

    async def left_open(self, want):
        """Wait until the open connections are `want`."""
        async with asyncio.timeout(5):
            while self.open != want:
                await asyncio.sleep(0.01)


@pytest.fixture
def serve(monkeypatch):
    monkeypatch.setattr(_http, "LOCAL_TIMEOUT", httpx.Timeout(5.0, read=0.3))

    def run(body):
        async def go():
            state = Server()
            server = await asyncio.start_server(state, "127.0.0.1", 0)
            try:
                async with asyncio.timeout(20):
                    await body(state, f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}")
            finally:
                await _http.aclose_all()
                server.close()

        asyncio.run(go())

    return run


async def ask(url, path="/chat"):
    return [e async for e in _http.sse_json(url + path, headers={}, payload={}, base_url=url)]


async def fill_pool(state, url, n):
    """Leave `n` idle connections in the pool."""
    await asyncio.gather(*(_http.client(url).post(url + "/chat", json={}) for _ in range(n)))
    assert state.conns == n


@pytest.mark.parametrize("headers_first", [False, True])
@pytest.mark.parametrize("dead", [1, 2, 5])
def test_the_retry_after_a_silent_connection_opens_a_new_one(serve, dead, headers_first):
    async def body(state, url):
        state.headers_first = headers_first
        await fill_pool(state, url, dead)
        state.dead = dead
        with pytest.raises(httpx.ReadTimeout):
            await ask(url)
        assert len(await ask(url)) == 1
        assert state.answered[-1] == dead + 1
        await ask(url)
        assert state.conns == dead + 1, "the new connection is reused"

    serve(body)


@pytest.mark.parametrize("headers_first", [False, True])
def test_the_openai_adapter_retries_on_a_new_connection_too(serve, monkeypatch, headers_first):
    monkeypatch.setenv("OPENAI_API_KEY", "made-up")

    async def body(state, url):
        provider = get_provider("openai:gpt-test", Config())
        provider.base_url = url
        state.headers_first = headers_first
        await fill_pool(state, url, 2)
        state.dead = 2
        with pytest.raises(ProviderError) as failed:
            [c async for c in provider.stream([Message("user", "hi")])]
        assert blip_delay(failed.value) == 1.0, "the brain plans this turn once more"
        [c async for c in provider.stream([Message("user", "hi")])]
        assert state.answered[-1] == 3

    serve(body)


def test_a_stream_still_running_on_the_old_pool_is_not_cut(serve):
    async def body(state, url):
        # Its own read timeout is longer: it is quiet while the others fail.
        async with _http.client(url).stream("POST", url + "/slow", json={}, timeout=10) as slow:
            await asyncio.gather(*(_http.client(url).post(url + "/chat", json={}) for _ in range(2)))
            state.dead = 3
            with pytest.raises(httpx.ReadTimeout):
                await ask(url)
            assert len(await ask(url)) == 1
            await asyncio.sleep(0.05)
            assert 1 in state.open, "its connection is not closed under it"
            state.resume.set()
            assert await slow.aread() == EVENT
        await state.left_open({4})

    serve(body)


def test_a_late_failure_on_the_old_pool_leaves_the_new_one(serve):
    async def body(state, url):
        await fill_pool(state, url, 1)
        old = _http.client(url)
        await _http.retire(old)
        await ask(url)
        new = _http.client(url)
        await _http.retire(old)
        assert _http.client(url) is new is not old

    serve(body)


def test_an_http_error_keeps_the_pool(serve):
    async def body(state, url):
        await fill_pool(state, url, 1)
        for _ in range(3):
            with pytest.raises(ProviderError) as busy:
                await ask(url, "/busy")
            assert busy.value.status == 503
        await ask(url)
        assert state.conns == 1

    serve(body)


def test_an_http_error_keeps_the_pool_of_the_openai_adapter(serve, monkeypatch):
    monkeypatch.setenv("OPENAI_API_KEY", "made-up")

    async def body(state, url):
        provider = get_provider("openai:gpt-test", Config())
        provider.base_url = url + "/busy"
        for _ in range(3):
            with pytest.raises(ProviderError) as busy:
                [c async for c in provider.stream([Message("user", "hi")])]
            assert busy.value.status == 503
        assert state.conns == 1

    serve(body)


def test_a_plain_call_still_running_on_the_old_pool_is_not_cut(serve):
    """The deciders and speech post and wait for the whole reply."""

    async def body(state, url):
        old = _http.client(url)
        call = asyncio.create_task(old.post(url + "/slow", json={}, timeout=10))
        async with asyncio.timeout(5):
            while not state.conns:
                await asyncio.sleep(0.01)
        await old.post(url + "/chat", json={})
        assert state.conns == 2
        await _http.retire(old)
        await asyncio.sleep(0.05)
        assert not old.is_closed
        state.resume.set()
        assert (await call).content == EVENT
        assert old.is_closed
        await state.left_open(set())

    serve(body)


@pytest.mark.parametrize("headers_first", [False, True])
def test_failures_in_a_row_leave_no_old_connections_open(serve, monkeypatch, headers_first):
    monkeypatch.setattr(_http, "LOCAL_TIMEOUT", httpx.Timeout(5.0, read=0.05))
    gc.disable()  # closed by the code, not by a lucky collection

    async def body(state, url):
        await fill_pool(state, url, 3)
        state.headers_first, state.dead = headers_first, 10**6
        for _ in range(20):
            with pytest.raises(httpx.ReadTimeout):
                await ask(url)
            await state.left_open(set())
        state.dead = 0
        assert len(await ask(url)) == 1
        await state.left_open({state.conns})

    try:
        serve(body)
    finally:
        gc.enable()


@pytest.mark.parametrize(("path", "dead"), [("/chat", 1), ("/slow", 0)])
def test_a_stopped_call_lets_the_old_pool_close(serve, path, dead):
    """Esc cancels the last call on a retired client, before or inside its reply."""

    async def body(state, url):
        state.dead = dead
        old = _http.client(url)
        call = asyncio.create_task(ask(url, path))
        async with asyncio.timeout(5):
            while not state.conns:
                await asyncio.sleep(0.01)
        await asyncio.sleep(0.05)
        await _http.retire(old)
        assert not old.is_closed
        call.cancel()
        with pytest.raises(asyncio.CancelledError):
            await call
        assert old.is_closed
        state.resume.set()
        await state.left_open(set())

    serve(body)


def test_one_timeout_on_a_healthy_network_costs_one_new_connection(serve):
    async def body(state, url):
        await fill_pool(state, url, 3)
        with pytest.raises(httpx.ReadTimeout):
            await ask(url, "/slow")
        for _ in range(5):
            assert len(await ask(url)) == 1
        assert state.conns == 4

    serve(body)


def test_a_failed_connect_keeps_the_client(serve):
    """A server that is down, or no network: no new client for each attempt."""

    async def body(state, url):
        nobody = "http://127.0.0.1:1"
        first = _http.client(nobody)
        for _ in range(3):
            with pytest.raises(httpx.ConnectError):
                await ask(nobody)
        assert _http.client(nobody) is first and not first.is_closed

    serve(body)


def test_a_dropped_client_is_freed_without_a_collection(serve):
    """A client whose loop has ended cannot be closed, only freed."""

    async def body(state, url):
        await ask(url)
        await asyncio.sleep(0.05)
        ref = weakref.ref(_http.client(url))
        gc.collect()
        gc.disable()
        try:
            _http._clients.clear()
            assert ref() is None
        finally:
            gc.enable()

    serve(body)


@pytest.mark.parametrize("adapter", ["sse_json", "openai"])
@pytest.mark.parametrize(
    ("error", "dropped"),
    [
        (httpx.ReadTimeout, True),
        (httpx.WriteTimeout, True),
        (httpx.ReadError, True),
        (httpx.WriteError, True),
        (httpx.ConnectError, False),
        (httpx.ConnectTimeout, False),
        (httpx.PoolTimeout, False),
        (httpx.RemoteProtocolError, False),
    ],
)
def test_which_errors_drop_the_pool(serve, monkeypatch, adapter, error, dropped):
    monkeypatch.setenv("OPENAI_API_KEY", "made-up")

    async def fail(self, request):
        raise error("made up", request=request)

    async def body(state, url):
        provider = get_provider("openai:gpt-test", Config())
        provider.base_url = url
        first = _http.client(url)
        monkeypatch.setattr(httpx.AsyncHTTPTransport, "handle_async_request", fail)
        with pytest.raises(error if adapter == "sse_json" else ProviderError):
            if adapter == "sse_json":
                await ask(url)
            else:
                [c async for c in provider.stream([Message("user", "hi")])]
        assert (_http.client(url) is not first) is dropped
        assert first.is_closed is dropped

    serve(body)


def test_a_failed_close_replaces_no_reply_and_no_error(serve, monkeypatch):
    async def fail(self):
        raise OSError("close failed")

    async def body(state, url):
        old = _http.client(url)
        call = asyncio.create_task(old.post(url + "/slow", json={}, timeout=10))
        async with asyncio.timeout(5):
            while not state.conns:
                await asyncio.sleep(0.01)
        with monkeypatch.context() as m:
            m.setattr(httpx.AsyncHTTPTransport, "aclose", fail)
            await _http.retire(old)
            state.resume.set()
            assert (await call).content == EVENT
            state.dead = 10**6
            with pytest.raises(httpx.ReadTimeout):
                await ask(url)

    serve(body)


def test_a_reply_that_fails_to_close_still_ends_its_call(serve):
    class Broken(httpx.AsyncByteStream):
        async def aclose(self):
            raise OSError("body close failed")

    async def body(state, url):
        old = _http.client(url)
        async with old.stream("POST", url + "/chat", json={}) as resp:
            await resp.aread()
        _http._running[old] = 1
        await _http.retire(old)
        assert not old.is_closed
        with pytest.raises(OSError):
            await _http._Body(Broken(), old).aclose()
        assert old.is_closed

    serve(body)
