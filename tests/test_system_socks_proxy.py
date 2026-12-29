"""A SOCKS proxy in the Windows settings (`socks=HOST:PORT`) or in ALL_PROXY
carries Freefall's requests. httpx refuses the first (`socks4://`) and needs
an extra package for the second, so doctor crashed and every hosted model call
failed before it was sent. A proxy that cannot be used is an error that names
its setting, never a direct connection.

Offline: a SOCKS server that answers by itself, on loopback. The host names
end in .test, which never resolves, so a request that skipped the proxy fails."""

from __future__ import annotations

import asyncio
import asyncio.proactor_events
import asyncio.selector_events
import json
import os
import socket
import struct
import sys
import threading
import urllib.request

import httpx
import pytest

from freefall import cli
from freefall.cli import _local_servers
from freefall.config import Config
from freefall.providers import _http

BODY = b'{"data": [{"id": "m"}]}'


class SocksServer:
    """Answers every SOCKS4, 4a or 5 CONNECT itself with one HTTP reply."""

    def __init__(self):
        self.asked: list[tuple[int, str, int]] = []  # (SOCKS version, host, port)
        self.sock = socket.create_server(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn, conn.makefile("rwb") as f:
                try:
                    self._answer(f)
                except (OSError, struct.error):
                    pass  # the client went away

    def _answer(self, f):
        def name() -> bytes:
            out = b""
            while (ch := f.read(1)) not in (b"\0", b""):
                out += ch
            return out

        version = f.read(1)[0]
        if version == 4:
            _, port, ip = struct.unpack("!BH4s", f.read(7))
            name()  # user id
            host = name().decode() if ip[:3] == b"\0\0\0" else socket.inet_ntoa(ip)
            f.write(b"\0\x5a" + bytes(6))
        else:
            f.read(f.read(1)[0])
            f.write(b"\5\0")
            f.flush()
            kind = f.read(4)[3]
            host = f.read(f.read(1)[0]).decode() if kind == 3 else socket.inet_ntoa(f.read(4))
            port = struct.unpack("!H", f.read(2))[0]
            f.write(b"\5\0\0\1" + bytes(6))
        f.flush()
        self.asked.append((version, host, port))
        while f.readline().strip():
            pass
        head = f"HTTP/1.1 200 OK\r\ncontent-length: {len(BODY)}\r\nconnection: close\r\n\r\n"
        f.write(head.encode() + BODY)
        f.flush()


@pytest.fixture
def socks():
    server = SocksServer()
    yield server
    server.sock.close()


def _system(monkeypatch, proxies: dict[str, str], bypass=lambda host: False):
    """What urllib reads from the Windows settings, on any OS."""
    for module in (urllib.request, httpx._utils):
        monkeypatch.setattr(module, "getproxies", lambda: dict(proxies))
    monkeypatch.setattr(urllib.request, "proxy_bypass", bypass)


def _windows_socks(port: int) -> dict[str, str]:
    # urllib.request.getproxies_registry() for ProxyServer = "socks=127.0.0.1:PORT".
    at = f"127.0.0.1:{port}"
    return {"socks": f"socks://{at}", "http": f"socks4://{at}", "https": f"socks4://{at}"}


def _env(monkeypatch, **proxies: str):
    """Only these proxy variables are set. They win over the system settings."""
    for name in [n for n in os.environ if n.lower().endswith("_proxy")]:
        monkeypatch.delenv(name)
    for name, url in proxies.items():
        monkeypatch.setenv(name, url)


@pytest.fixture(autouse=True)
def never_direct(monkeypatch):
    """No request may open a connection to an address outside this computer."""
    seen = []

    def outside(address) -> bool:
        if direct := isinstance(address, tuple) and not str(address[0]).startswith(("127.", "::1", "localhost")):
            seen.append(address)
        return direct

    real = socket.socket.connect

    def connect(self, address):
        if outside(address):
            raise ConnectionRefusedError("a direct connection")
        return real(self, address)

    monkeypatch.setattr(socket.socket, "connect", connect)
    for loop in (asyncio.selector_events.BaseSelectorEventLoop, asyncio.proactor_events.BaseProactorEventLoop):

        async def sock_connect(self, sock, address, real=loop.sock_connect):
            if outside(address):
                raise ConnectionRefusedError("a direct connection")
            return await real(self, sock, address)

        monkeypatch.setattr(loop, "sock_connect", sock_connect)
    yield
    assert seen == [], "a request skipped the proxy"


def _call(url: str):
    """One hosted model call, the way every provider makes it."""

    async def call():
        try:
            return await _http.post_json(url, headers={}, payload={})
        finally:
            await _http.aclose_all()

    return asyncio.run(call())


def _closed_port() -> int:
    with socket.create_server(("127.0.0.1", 0)) as s:
        return s.getsockname()[1]


def _servers(**base_urls: str) -> dict[str, str]:
    """What doctor prints for each local model server."""
    cfg = Config()
    for vendor in ("ollama", "lmstudio", "vllm"):
        cfg.base_urls[vendor] = base_urls.get(vendor, f"http://127.0.0.1:{_closed_port()}/v1")
    return dict(asyncio.run(_local_servers(cfg)))


def test_doctor_checks_local_servers_behind_a_windows_socks_proxy(monkeypatch):
    _system(monkeypatch, _windows_socks(9))
    rows = _servers()
    assert list(rows) == ["ollama", "lmstudio", "vllm"]
    assert all(status.startswith("not running") for status in rows.values())


def test_model_calls_go_through_a_windows_socks_proxy(monkeypatch, socks):
    _system(monkeypatch, _windows_socks(socks.port))
    # SOCKS4 looks names up here, so the address is a literal one.
    assert _call("http://192.0.2.7/v1/x") == json.loads(BODY)
    assert socks.asked == [(4, "192.0.2.7", 80)]


def test_doctor_checks_local_servers_with_all_proxy_socks5(monkeypatch):
    _env(monkeypatch, ALL_PROXY="socks5://127.0.0.1:9", HTTPS_PROXY="http://127.0.0.1:9")
    assert all(status.startswith("not running") for status in _servers().values())


def test_model_calls_go_through_all_proxy_socks5(monkeypatch, socks):
    _env(monkeypatch, ALL_PROXY=f"socks5://127.0.0.1:{socks.port}")
    assert _call("http://model.test/v1/x") == json.loads(BODY)
    assert socks.asked == [(5, "model.test", 80)]


@pytest.mark.parametrize("scheme", ["socks5", "socks4", "http"])
def test_a_dead_proxy_is_an_error_that_names_the_setting(monkeypatch, socks, scheme):
    dead = _closed_port()
    _env(monkeypatch, ALL_PROXY=f"{scheme}://user:hunter2-secret@127.0.0.1:{dead}")
    with pytest.raises(httpx.ConnectError) as err:
        _call("http://192.0.2.7/v1/x")
    assert f"the proxy in ALL_PROXY ({scheme}://127.0.0.1:{dead})" in str(err.value)
    assert "hunter2" not in str(err.value) and socks.asked == []


@pytest.mark.parametrize(
    ("url", "why"),
    [
        ("ftp://user:hunter2-secret@127.0.0.1:9", "ALL_PROXY (ftp://127.0.0.1:9): use http, https, socks4 or socks5"),
        ("socks5://127.0.0.1:port", "ALL_PROXY has no valid host and port"),
    ],
    ids=["unknown-scheme", "bad-port"],
)
def test_a_proxy_of_no_use_fails_the_call_and_doctor_reports_it(monkeypatch, capsys, tmp_path, socks, url, why):
    _env(monkeypatch, ALL_PROXY=url)
    with pytest.raises(httpx.ConnectError) as err:
        _call("http://192.0.2.7/v1/x")
    assert why in str(err.value) and "hunter2" not in str(err.value) and socks.asked == []

    cfg = Config(provider="gemini:x", decider="local", data_dir=tmp_path)
    for vendor in ("ollama", "lmstudio", "vllm"):
        cfg.base_urls[vendor] = "http://127.0.0.1:9/v1"
    monkeypatch.setattr(cli, "_config_from_args", lambda args: cfg)
    monkeypatch.setattr(cli, "_perm_checks", lambda: [])
    monkeypatch.setattr(cli, "app_selection", lambda: (None, None))
    monkeypatch.setattr(cli, "agent_accounts_check", lambda: [])
    cli.main(["doctor"])
    out = " ".join(capsys.readouterr().out.split())
    assert "Proxy: " in out and why in out and "hunter2" not in out
    assert "Local OpenAI-compatible servers:" in out and "Agent CLIs signed in" in out


def test_doctor_names_the_proxy_when_a_remote_server_is_out_of_reach(monkeypatch):
    dead = _closed_port()
    _system(monkeypatch, _windows_socks(dead))
    monkeypatch.setattr(urllib.request, "getproxies_environment", dict)
    rows = _servers(vllm="https://192.0.2.7/v1")
    system = {"win32": "Windows", "darwin": "macOS"}.get(sys.platform, "system")
    assert f"the proxy in the {system} proxy settings (socks4://127.0.0.1:{dead})" in rows["vllm"]
    assert "proxy" not in rows["ollama"]


def test_the_speech_model_download_uses_the_proxy_and_names_it(monkeypatch, tmp_path):
    from freefall.audio import local_speech

    monkeypatch.setattr(local_speech, "model_dir", lambda spec: tmp_path)
    _env(monkeypatch, ALL_PROXY=f"socks5://127.0.0.1:{_closed_port()}")
    with pytest.raises(local_speech.LocalSpeechError, match="the proxy in ALL_PROXY"):
        local_speech.install(next(iter(local_speech.MODELS)), copies=[])


@pytest.mark.parametrize(("scheme", "version"), [("socks5", 5), ("socks5h", 5), ("socks4a", 4)])
def test_the_proxy_looks_up_the_name(monkeypatch, socks, scheme, version):
    from freefall import system_proxy

    _env(monkeypatch, ALL_PROXY=f"{scheme}://127.0.0.1:{socks.port}")
    assert _call("http://model.test/v1/x") == json.loads(BODY)
    with system_proxy.sync_client() as c:
        assert c.get("http://model.test/").json() == json.loads(BODY)
    assert socks.asked == [(version, "model.test", 80)] * 2


def test_a_socks_address_without_a_port_means_1080():
    from freefall import system_proxy

    assert system_proxy._socks_args("socks5://proxy.test/")[0] == "socks5://proxy.test:1080"


def test_hosts_the_settings_exempt_skip_the_proxy(monkeypatch, socks):
    from freefall import system_proxy

    seen = []

    def bypass(host):
        seen.append(host)
        return True

    _system(monkeypatch, _windows_socks(socks.port), bypass)
    dead = _closed_port()
    with system_proxy.sync_client() as c, pytest.raises(httpx.ConnectError):
        c.get(f"http://127.0.0.1:{dead}/")
    assert seen == [f"127.0.0.1:{dead}"] and socks.asked == []


def test_an_http_proxy_and_no_proxy_are_still_httpx_own(monkeypatch):
    from freefall import system_proxy

    _env(monkeypatch, HTTPS_PROXY="http://127.0.0.1:9", NO_PROXY="inside.test")
    with system_proxy.sync_client() as c:
        via = c._transport_for_url(httpx.URL("https://model.test"))
        assert type(via._inner._pool).__name__ == "HTTPProxy"
        assert c._transport_for_url(httpx.URL("https://inside.test")) is c._transport
    _env(monkeypatch)
    _system(monkeypatch, {})
    with system_proxy.sync_client() as c:
        assert type(c._transport) is httpx.HTTPTransport and not c._mounts
