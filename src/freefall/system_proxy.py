"""HTTP clients that work, or say what is wrong, with the system's proxy.

httpx reads the proxy settings itself, but it takes only http, https and (with
an extra package) socks5 addresses, and refuses to build a client otherwise.
On Windows a SOCKS proxy set in the system settings (`socks=127.0.0.1:1080`)
reaches it as `socks4://`, so `freefall doctor` ended in a traceback and every
hosted model call failed before it was sent. python-socks, which Live already
uses, opens those connections here instead.

A request never falls back to a direct connection: a proxy that is down, or
that Freefall cannot use, is an error that names the setting it came from.
"""

from __future__ import annotations

import os
import ssl
import sys
import urllib.request
from typing import Any
from urllib.parse import urlsplit

import httpcore
import httpx
from httpx._utils import get_environment_proxies  # the settings httpx itself would use

_SOCKS = ("socks4", "socks4a", "socks5", "socks5h")


def _setting(pattern: str) -> str:
    """Where the proxy for "https://" (or "http://", "all://") was set."""
    scheme = pattern.partition(":")[0]
    if urllib.request.getproxies_environment():  # when any is set, urllib reads no system settings
        name = f"{scheme}_proxy"
        return next((k for k, v in os.environ.items() if v and k.lower() == name), name.upper())
    system = {"win32": "Windows", "darwin": "macOS"}.get(sys.platform, "system")
    return f"the {system} proxy settings"


def _named(pattern: str, url: str) -> str:
    """The setting and its address, without a user name or password."""
    try:
        parts = urlsplit(url)
        host = f"[{parts.hostname}]" if ":" in (parts.hostname or "") else parts.hostname or ""
        address = f"{parts.scheme}://{host}" + (f":{parts.port}" if parts.port else "")
    except ValueError:  # such as a port that is not a number
        return _setting(pattern)
    return f"{_setting(pattern)} ({address})"


def _fault(pattern: str, url: str) -> str | None:
    """Why this proxy can never work, or None."""
    try:
        parts = urlsplit(url)
        usable = bool(parts.hostname) and parts.port != 0
    except ValueError:
        usable = False
    if not usable:
        return f"The proxy in {_setting(pattern)} has no valid host and port."
    if parts.scheme.lower() not in ("http", "https", *_SOCKS):
        return f"Freefall cannot use the proxy in {_named(pattern, url)}: use http, https, socks4 or socks5."
    return None


def problems() -> list[str]:
    """One line for each proxy setting that Freefall cannot use, for doctor."""
    found = [_fault(pattern, url) for pattern, url in get_environment_proxies().items() if url]
    return list(dict.fromkeys(line for line in found if line))


def _socks_args(url: str) -> tuple[str, dict[str, Any]]:
    """(URL python-socks reads, its options). "h" and "a" mean the proxy looks
    up host names; SOCKS5 always does, as in httpx."""
    parts = urlsplit(url)
    address = parts.netloc if parts.port else f"{parts.netloc.rstrip(':')}:1080"
    if parts.scheme.lower() in ("socks4", "socks4a"):
        return f"socks4://{address}", {"rdns": parts.scheme.lower() == "socks4a"}
    return f"socks5://{address}", {"rdns": True}


class _AsyncSocks(httpcore.AnyIOBackend):
    def __init__(self, url: str):
        self._url, self._options = _socks_args(url)

    async def connect_tcp(self, host, port, timeout=None, local_address=None, socket_options=None):
        if urllib.request.proxy_bypass(f"{host}:{port}"):  # NO_PROXY, or the exceptions in the Windows settings
            return await super().connect_tcp(host, port, timeout, local_address, socket_options)
        from anyio.abc import SocketStream
        from httpcore._backends.anyio import AnyIOStream
        from python_socks import ProxyError
        from python_socks.async_.asyncio import Proxy

        try:
            sock = await Proxy.from_url(self._url, **self._options).connect(host, port, timeout=timeout)
        except TimeoutError as exc:
            raise httpcore.ConnectTimeout(str(exc)) from exc
        except (OSError, ProxyError) as exc:
            raise httpcore.ConnectError(str(exc)) from exc
        return AnyIOStream(await SocketStream.from_socket(sock))


class _Socks(httpcore.SyncBackend):
    def __init__(self, url: str):
        self._url, self._options = _socks_args(url)

    def connect_tcp(self, host, port, timeout=None, local_address=None, socket_options=None):
        if urllib.request.proxy_bypass(f"{host}:{port}"):
            return super().connect_tcp(host, port, timeout, local_address, socket_options)
        from httpcore._backends.sync import SyncStream
        from python_socks import ProxyError
        from python_socks.sync import Proxy

        try:
            sock = Proxy.from_url(self._url, **self._options).connect(host, port, timeout=timeout)
        except TimeoutError as exc:
            raise httpcore.ConnectTimeout(str(exc)) from exc
        except (OSError, ProxyError) as exc:
            raise httpcore.ConnectError(str(exc)) from exc
        return SyncStream(sock)


class _Refused(httpx.BaseTransport, httpx.AsyncBaseTransport):
    """Stands in for a proxy that cannot be used, so nothing goes direct."""

    def __init__(self, why: str):
        self._why = why

    def handle_request(self, request):
        raise httpx.ConnectError(self._why, request=request)

    async def handle_async_request(self, request):
        raise httpx.ConnectError(self._why, request=request)


# Errors that mean the connection was never made. Later ones are the server's.
_NOT_CONNECTED = (httpx.ConnectError, httpx.ConnectTimeout, httpx.ProxyError)


class _Through(httpx.BaseTransport, httpx.AsyncBaseTransport):
    """A transport through one proxy whose connection errors name its setting."""

    def __init__(self, inner: Any, name: str):
        self._inner, self._name = inner, name

    def _explain(self, exc: Exception) -> Exception:
        return type(exc)(f"No connection through the proxy in {self._name}: {str(exc) or type(exc).__name__}")

    def handle_request(self, request):
        try:
            return self._inner.handle_request(request)
        except _NOT_CONNECTED as exc:
            raise self._explain(exc) from exc

    async def handle_async_request(self, request):
        try:
            return await self._inner.handle_async_request(request)
        except _NOT_CONNECTED as exc:
            raise self._explain(exc) from exc

    def close(self) -> None:
        self._inner.close()

    async def aclose(self) -> None:
        await self._inner.aclose()


def _socks_transport(url: str, limits: httpx.Limits, tls: ssl.SSLContext, is_async: bool):
    transport = (httpx.AsyncHTTPTransport if is_async else httpx.HTTPTransport)(verify=tls, limits=limits)
    pool = httpcore.AsyncConnectionPool if is_async else httpcore.ConnectionPool
    transport._pool = pool(  # httpx has no option for the network backend
        ssl_context=tls,
        max_connections=limits.max_connections,
        max_keepalive_connections=limits.max_keepalive_connections,
        keepalive_expiry=limits.keepalive_expiry,
        network_backend=(_AsyncSocks if is_async else _Socks)(url),
    )
    return transport


def _client(cls, is_async: bool, limits: httpx.Limits, kwargs: dict[str, Any]):
    proxies = get_environment_proxies()
    if not any(proxies.values()):
        return cls(limits=limits, **kwargs)
    http = httpx.AsyncHTTPTransport if is_async else httpx.HTTPTransport
    tls = httpx.create_ssl_context()  # one for all: loading the root certificates is slow
    mounts: dict[str, Any] = {}
    for pattern, url in proxies.items():
        if url is None:  # NO_PROXY
            mounts[pattern] = None
        elif why := _fault(pattern, url):
            mounts[pattern] = _Refused(why)
        else:
            socks = urlsplit(url).scheme.lower() in _SOCKS
            inner = (
                _socks_transport(url, limits, tls, is_async) if socks else http(verify=tls, proxy=url, limits=limits)
            )
            mounts[pattern] = _Through(inner, _named(pattern, url))
    # A transport of our own stops httpx from reading the same settings again.
    return cls(transport=http(verify=tls, limits=limits), mounts=mounts, **kwargs)


# httpx's own default limits.
_LIMITS = httpx.Limits(max_connections=100, max_keepalive_connections=20)


def async_client(*, limits: httpx.Limits = _LIMITS, **kwargs: Any) -> httpx.AsyncClient:
    """httpx.AsyncClient on the system proxy, SOCKS included."""
    return _client(httpx.AsyncClient, True, limits, kwargs)


def sync_client(*, limits: httpx.Limits = _LIMITS, **kwargs: Any) -> httpx.Client:
    """httpx.Client on the system proxy, SOCKS included."""
    return _client(httpx.Client, False, limits, kwargs)
