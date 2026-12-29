"""Offline regression tests for WebSocket system proxy handling (`ws_proxy`).

Windows' `urllib.request.getproxies_registry()` reports a configured SOCKS
proxy as `socks://host:port` (plus `socks4://host:port` for http/https).
`websockets` 15.0.1 rejects `socks://` with `InvalidProxy` and ignores
`ALL_PROXY` when no scheme-specific proxy is set.
"""

from __future__ import annotations

import asyncio
import subprocess
import sys
from unittest.mock import AsyncMock

import pytest
from python_socks import ProxyType
from python_socks.async_.asyncio import Proxy as SocksProxy
from websockets.exceptions import InvalidProxy

from freefall.config import ws_proxy
from freefall.live.gemini import GeminiLiveBackend
from freefall.live.openai import OpenAIRealtimeBackend
from freefall.point.dexter import DexterPointer
from freefall.providers.openai_realtime import OpenAIRealtime

WINDOWS_SOCKS_ONLY = {
    "socks": "socks://127.0.0.1:1080",
    "http": "socks4://127.0.0.1:1080",
    "https": "socks4://127.0.0.1:1080",
}

WINDOWS_MIXED = {
    "http": "http://127.0.0.1:7890",
    "https": "http://127.0.0.1:7890",
    "socks": "socks://127.0.0.1:1080",
}


def _spy_socks_proxy(monkeypatch: pytest.MonkeyPatch) -> tuple[list[dict], AsyncMock]:
    captured: list[dict] = []
    real_init = SocksProxy.__init__

    def record_init(
        self,
        proxy_type,
        host,
        port,
        username=None,
        password=None,
        rdns=None,
        forward=None,
        loop=None,
    ):
        captured.append(
            {
                "proxy_type": proxy_type,
                "host": host,
                "port": port,
                "username": username,
                "password": password,
                "rdns": rdns,
            }
        )
        real_init(self, proxy_type, host, port, username, password, rdns, forward, loop)

    dial = AsyncMock(side_effect=OSError("mock SOCKS dial"))
    monkeypatch.setattr(SocksProxy, "__init__", record_init)
    monkeypatch.setattr(SocksProxy, "connect", dial)
    return captured, dial


def _set_proxies(monkeypatch: pytest.MonkeyPatch, proxies: dict[str, str], *, bypass: bool = False) -> None:
    monkeypatch.setattr("urllib.request.getproxies", lambda: dict(proxies))
    monkeypatch.setattr("urllib.request.proxy_bypass", lambda _host: bypass)


async def _connect_caller(caller: str) -> None:
    if caller == "gemini-live":
        await GeminiLiveBackend(api_key="k", base_url="https://live.invalid").connect("sys", [])
    elif caller == "openai-live":
        await OpenAIRealtimeBackend(api_key="k", base_url="https://live.invalid").connect("sys", [])
    elif caller == "openai-realtime":
        await anext(OpenAIRealtime(model="gpt-realtime", api_key="k", base_url="https://live.invalid").stream([]))
    elif caller == "dexter":
        await DexterPointer(url="ws://dexter.invalid:9000/ws")._open()
    else:
        raise AssertionError(f"unknown caller: {caller}")


def _expected_target(caller: str) -> tuple[str, int]:
    return ("dexter.invalid", 9000) if caller == "dexter" else ("live.invalid", 443)


@pytest.mark.parametrize(
    "caller",
    ["gemini-live", "openai-live", "openai-realtime", "dexter"],
)
def test_windows_socks_registry_proxy_works_across_all_ws_callers(caller: str, monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, WINDOWS_SOCKS_ONLY)
    captured, dial = _spy_socks_proxy(monkeypatch)

    async def run():
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(
            loop,
            "create_connection",
            AsyncMock(side_effect=AssertionError("unexpected direct connection")),
        )
        with pytest.raises(OSError, match="mock SOCKS dial"):
            await _connect_caller(caller)

    asyncio.run(run())
    dial.assert_awaited_once()
    assert dial.await_args.args == _expected_target(caller)
    assert captured == [
        {
            "proxy_type": ProxyType.SOCKS5,
            "host": "127.0.0.1",
            "port": 1080,
            "username": None,
            "password": None,
            "rdns": True,
        }
    ]


def test_windows_mixed_registry_prefers_normalized_socks(monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, WINDOWS_MIXED)
    captured, dial = _spy_socks_proxy(monkeypatch)

    async def run():
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(
            loop,
            "create_connection",
            AsyncMock(side_effect=AssertionError("unexpected direct connection")),
        )
        with pytest.raises(OSError, match="mock SOCKS dial"):
            await GeminiLiveBackend(api_key="k", base_url="https://live.invalid").connect("sys", [])

    asyncio.run(run())
    dial.assert_awaited_once()
    assert dial.await_args.args == ("live.invalid", 443)
    assert captured[0]["proxy_type"] == ProxyType.SOCKS5
    assert captured[0]["rdns"] is True


@pytest.mark.parametrize(
    ("proxy_url", "expected_rdns"),
    [
        ("socks5://127.0.0.1:1080", False),
        ("socks://127.0.0.1:1080", True),
    ],
)
@pytest.mark.parametrize("caller", ["gemini-live", "openai-live"])
def test_all_proxy_only_never_silently_connects_direct(
    proxy_url: str,
    expected_rdns: bool,
    caller: str,
    monkeypatch: pytest.MonkeyPatch,
):
    _set_proxies(monkeypatch, {"all": proxy_url})
    captured, dial = _spy_socks_proxy(monkeypatch)

    async def run():
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(
            loop,
            "create_connection",
            AsyncMock(side_effect=AssertionError("unexpected direct connection")),
        )
        with pytest.raises(OSError, match="mock SOCKS dial"):
            await _connect_caller(caller)

    asyncio.run(run())
    dial.assert_awaited_once()
    assert dial.await_args.args == ("live.invalid", 443)
    assert captured[0]["proxy_type"] == ProxyType.SOCKS5
    assert captured[0]["host"] == "127.0.0.1"
    assert captured[0]["port"] == 1080
    assert captured[0]["rdns"] is expected_rdns


def test_all_proxy_http_is_returned_for_wss(monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {"all": "http://127.0.0.1:7890"})
    assert ws_proxy("wss://live.invalid/v1") == "http://127.0.0.1:7890"


def test_proxy_specificity_precedence(monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {"https": "http://127.0.0.1:7890", "all": "socks5://127.0.0.1:1080"})
    assert ws_proxy("wss://live.invalid/v1") is True

    _set_proxies(monkeypatch, {"wss": "socks5://127.0.0.1:1081", "socks": "socks://127.0.0.1:1080"})
    assert ws_proxy("wss://live.invalid/v1") is True

    _set_proxies(monkeypatch, {"http": "http://127.0.0.1:7890", "all": "socks5://127.0.0.1:1080"})
    assert ws_proxy("wss://live.invalid/v1") == "socks5://127.0.0.1:1080"
    assert ws_proxy("ws://dexter.invalid:9000/ws") is True


@pytest.mark.parametrize(
    "proxies",
    [
        {"socks": "socks://127.0.0.1:1080"},
        {"all": "socks5://127.0.0.1:1080"},
    ],
)
def test_proxy_bypass_connects_directly(proxies: dict[str, str], monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, proxies, bypass=True)
    proxied = AsyncMock(side_effect=AssertionError("unexpected proxy dial"))
    monkeypatch.setattr(SocksProxy, "connect", proxied)

    async def run():
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(loop, "create_connection", AsyncMock(side_effect=OSError("direct dial")))
        with pytest.raises(OSError, match="direct dial"):
            await GeminiLiveBackend(api_key="k", base_url="https://live.invalid").connect("sys", [])

    asyncio.run(run())
    proxied.assert_not_awaited()


@pytest.mark.parametrize(
    "url",
    [
        "wss://127.0.0.1:9/v1",
        "ws://localhost:8765",
        "wss://localhost.:9/v1",
        "wss://[::1]:9/v1",
        "wss://[::ffff:127.0.0.1]:9/v1",
    ],
)
def test_loopback_always_skips_proxy(url: str, monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {"socks": "socks://127.0.0.1:1080", "all": "socks5://127.0.0.1:1080"})
    assert ws_proxy(url) is None


def test_socks_credentials_are_preserved(monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {"socks": "socks://user:secret@127.0.0.1:1080"})
    assert ws_proxy("wss://live.invalid/v1") == "socks5h://user:secret@127.0.0.1:1080"
    captured, dial = _spy_socks_proxy(monkeypatch)

    async def run():
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(
            loop,
            "create_connection",
            AsyncMock(side_effect=AssertionError("unexpected direct connection")),
        )
        with pytest.raises(OSError, match="mock SOCKS dial"):
            await GeminiLiveBackend(api_key="k", base_url="https://live.invalid").connect("sys", [])

    asyncio.run(run())
    dial.assert_awaited_once()
    assert captured[0]["username"] == "user"
    assert captured[0]["password"] == "secret"


def test_socks_ipv6_host_is_preserved(monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {"socks": "socks://[::1]:1080"})
    assert ws_proxy("wss://live.invalid/v1") == "socks5h://[::1]:1080"


@pytest.mark.parametrize(
    "proxy_url",
    [
        "socks4://127.0.0.1:1080",
        "socks4a://127.0.0.1:1080",
        "socks5://127.0.0.1:1080",
        "socks5h://127.0.0.1:1080",
    ],
)
def test_explicit_socks_schemes_stay_untouched(proxy_url: str, monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {"socks": proxy_url})
    assert ws_proxy("wss://live.invalid/v1") is True


def test_explicit_socks4_dials_socks4_without_rdns(monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {"socks": "socks4://127.0.0.1:1080"})
    captured, dial = _spy_socks_proxy(monkeypatch)

    async def run():
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(
            loop,
            "create_connection",
            AsyncMock(side_effect=AssertionError("unexpected direct connection")),
        )
        with pytest.raises(OSError, match="mock SOCKS dial"):
            await GeminiLiveBackend(api_key="k", base_url="https://live.invalid").connect("sys", [])

    asyncio.run(run())
    dial.assert_awaited_once()
    assert captured[0]["proxy_type"] == ProxyType.SOCKS4
    assert captured[0]["rdns"] is False


@pytest.mark.parametrize(
    "proxies",
    [
        {"socks": "SOCKS://127.0.0.1:1080"},
        {"socks": "HTTP://127.0.0.1:1080"},
        {"socks": "127.0.0.1:1080"},
        {"https": "socks://127.0.0.1:1080"},
        {"socks": " socks://127.0.0.1:1080 "},
        {"wss": "   ", "socks": "http://127.0.0.1:1080"},
    ],
)
def test_case_whitespace_and_bare_socks_normalize_to_socks5h(
    proxies: dict[str, str],
    monkeypatch: pytest.MonkeyPatch,
):
    _set_proxies(monkeypatch, proxies)
    assert ws_proxy("wss://live.invalid/v1") == "socks5h://127.0.0.1:1080"


def test_empty_proxies_delegates_to_websockets(monkeypatch: pytest.MonkeyPatch):
    _set_proxies(monkeypatch, {})
    assert ws_proxy("wss://api.example/v1") is True


@pytest.mark.parametrize(
    "proxies",
    [
        {"all": "ftp://127.0.0.1:21"},
        {"socks": "socks://"},
        {"socks": "socks6://127.0.0.1:1080"},
    ],
)
def test_invalid_proxy_fails_loudly_without_direct_fallback(
    proxies: dict[str, str],
    monkeypatch: pytest.MonkeyPatch,
):
    _set_proxies(monkeypatch, proxies)

    async def run():
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(
            loop,
            "create_connection",
            AsyncMock(side_effect=AssertionError("unexpected direct connection")),
        )
        with pytest.raises(InvalidProxy):
            await GeminiLiveBackend(api_key="k", base_url="https://live.invalid").connect("sys", [])

    asyncio.run(run())


def test_config_import_keeps_urllib_request_lazy():
    proc = subprocess.run(
        [sys.executable, "-c", "import sys, freefall.config; assert 'urllib.request' not in sys.modules"],
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
