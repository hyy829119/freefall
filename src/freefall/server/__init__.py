"""WebSocket sessions and an owner-only local control channel.

POSIX uses a unix socket in ~/.freefall (0700). Windows has no asyncio unix
server, so there the control channel is a loopback TCP port; its port and a
random per-run token go to ~/.freefall/control-<port>.json, protected by the
user profile's ACLs, and every request must carry that token.
"""

import asyncio
import base64
from dataclasses import replace
import functools
import hashlib
import hmac
import itertools
import json
import logging
import os
import secrets
import struct
import sys
import tempfile
import time
from pathlib import Path

from websockets.asyncio.server import serve as listen
from websockets.exceptions import ConnectionClosed, InvalidMessage, InvalidUpgrade

from .dispatch import DryRunOnly, MissingKey
from .session import Session
from .. import redact
from ..tasks import queue
from ..private_fs import require_private_dir

_CONTROL_LINE_LIMIT = 2 << 20  # 2 MiB: holds a 6-30 s PCM16 mic-test clip as base64
_MAX_TRANSCRIBE_PCM_BYTES = 24_000 * 2 * 30  # 1.44 MiB (30 s @ 24 kHz mono PCM16)


def socket_path(port):
    directory = Path.home() / ".freefall"
    require_private_dir(directory, "~/.freefall must be private (0700)")
    if sys.platform == "win32":
        return directory / f"control-{port}.json"
    return directory / f"control-{port}.sock"


# The app that starts this brain puts a fresh random token here (public
# #958). Read once and removed from the environment, so programs the brain
# starts never inherit it; never logged, never written anywhere.
OWNER_TOKEN_ENV = "FREEFALL_OWNER_TOKEN"

# The token itself never crosses the socket. The app sends a fresh nonce and
# HMAC(token, APP_ROLE + nonce); the brain answers HMAC(token, BRAIN_ROLE +
# nonce) in session.created. Each side proves it holds the token, and the
# two labels keep one side's proof from being replayed as the other's.
OWNER_APP_ROLE = b"freefall owner app\n"
OWNER_BRAIN_ROLE = b"freefall owner brain\n"


_UNSET = object()


def take_owner_token(stdin=None, *, from_stdin: bool = False) -> str | None:
    """Read the launch owner token once and remove any legacy env entry.

    With `from_stdin=True` (#2275), read one bounded line from `stdin` so the
    secret never enters the process environment block (which OS tools can read
    for the life of the process). Fails closed with ValueError if stdin closes
    or delivers a malformed token, so an owner-only launch can never downgrade
    into an open brain.
    """
    env_token = os.environ.pop(OWNER_TOKEN_ENV, None)
    if from_stdin:
        stream = stdin if stdin is not None else sys.stdin.buffer
        raw = stream.readline(4096)
        if isinstance(raw, bytes):
            try:
                line = raw.decode("utf-8")
            except UnicodeDecodeError:
                raise ValueError("invalid owner token on stdin") from None
        else:
            line = raw
        token = line.rstrip("\r\n")
        if not (32 <= len(token) <= 256 and token.isascii() and token.isprintable()):
            raise ValueError("missing or invalid owner token on stdin")
        return token
    return env_token if env_token and len(env_token) >= 32 else None


def owner_proof(token: str, role: bytes, nonce: str) -> str:
    return hmac.new(token.encode(), role + nonce.encode(), hashlib.sha256).hexdigest()


def _valid_nonce(nonce) -> bool:
    return isinstance(nonce, str) and 32 <= len(nonce) <= 128 and nonce.isascii() and nonce.isalnum()


class Hub:
    def __init__(self, cfg, owner_token=None):
        self.cfg = cfg
        self.sessions = set()
        # A session that proves this token in session.create is the app that
        # started the brain: it may set the user's settings (Drive,
        # confirmations, the Live provider). A brain started with a token
        # serves that app only; a brain started by hand (no token) serves any
        # local client, and those can only make settings stricter.
        self._owner_token = owner_token
        # Task ids for every session of this brain: a reconnect starts a new
        # session but never reuses an id, so an MCP client polling an id from
        # before it gets "unknown task", not a newer task (public #1039).
        self.task_ids = functools.partial(next, itertools.count(1))
        self._nonces = set()  # owner nonces already used: a proof is good once
        self._control_tasks: set[asyncio.Task] = set()  # control requests in flight

    @property
    def owner_only(self) -> bool:
        return self._owner_token is not None

    def owner_proof(self, data) -> str | None:
        """The brain's answer when `data` proves the owner token, else None.
        Pops the owner fields so nothing after this sees them."""
        nonce = data.pop("owner_nonce", None)
        presented = data.pop("owner_proof", None)
        data.pop("owner_token", None)  # the old form: the raw token is no longer accepted
        token = self._owner_token
        if token is None or not _valid_nonce(nonce) or not isinstance(presented, str) or nonce in self._nonces:
            return None
        if not hmac.compare_digest(presented.encode(), owner_proof(token, OWNER_APP_ROLE, nonce).encode()):
            return None
        self._nonces.add(nonce)
        return owner_proof(token, OWNER_BRAIN_ROLE, nonce)

    def is_owner(self, data) -> bool:
        return self.owner_proof(data) is not None

    async def websocket(self, ws):
        if ws.request.path != "/v1/session":
            reason = (
                "owner-only" if ws.request.path == "/v1/freefall-probe" and self.owner_only else "expected /v1/session"
            )
            await ws.close(1008, reason)
            return
        s = Session(self.cfg, ws, task_ids=self.task_ids)
        try:
            async with asyncio.timeout(10):
                raw = await ws.recv()
            if not isinstance(raw, str):
                raise ValueError
            first = json.loads(raw)
            if not isinstance(first["data"], dict):
                raise ValueError
            if first["type"] != "session.create":
                raise ValueError
            proof = self.owner_proof(first["data"])  # pops the owner fields before anything sees the data
            if proof is None and self.owner_only:
                # The app's brain: another local process or user gets no
                # session, so no planning on the user's keys and no notes.
                await ws.close(1008, "this brain serves only the app that started it")
                return
            s.owner = proof is not None
            s.owner_proof = proof
            await s.create(first["data"])
            self.sessions.add(s)
            async for msg in ws:
                try:
                    await s.receive(msg)
                except DryRunOnly as exc:
                    await s.emit("error", code="dry_run_only", message=str(exc))
                except MissingKey as exc:
                    await s.emit("error", code="missing_key", message=str(exc))
                except queue.AllChecked as exc:
                    await s.emit("error", code="nothing_to_do", message=str(exc))
                except (
                    ValueError,
                    TypeError,
                    KeyError,
                    AttributeError,
                    RecursionError,
                    OverflowError,
                    SyntaxError,
                    struct.error,
                    OSError,
                ):
                    await s.emit(
                        "error",
                        code="bad_event",
                        message="Invalid event or busy session",
                    )
        except (ValueError, TypeError, KeyError, IndexError, RecursionError, TimeoutError):
            await ws.close(1008, "invalid session.create or missing consent")
        except ConnectionClosed:
            pass
        finally:
            self.sessions.discard(s)
            await s.close()

    async def _transcribe_test(self, req: dict) -> dict:
        """Reuse the brain's warm on-device speech model for Settings > Voice mic tests.

        Only serves matching on-device models (never runs desktop actions, never makes
        cloud requests, and signals fallback cleanly when the requested model differs).
        """
        from ..audio import local_speech
        from ..audio.stt import make_stt

        req_stt = req.get("stt")
        if req_stt is not None and not isinstance(req_stt, str):
            raise ValueError("invalid stt")
        target_spec = (req_stt or self.cfg.stt or "").strip()
        if not local_speech.is_local(target_spec) or not local_speech.is_local(self.cfg.stt):
            return {"fallback": True, "reason": "non_local"}
        if local_speech.canonical_spec(target_spec) != local_speech.canonical_spec(self.cfg.stt):
            return {"fallback": True, "reason": "stt_mismatch"}

        audio_b64 = req.get("audio_b64")
        rate = req.get("rate")
        language = req.get("language")
        if not isinstance(audio_b64, str) or len(audio_b64) > 2_000_000:
            raise ValueError("invalid audio")
        if type(rate) is not int or not (8000 <= rate <= 96000):
            raise ValueError("invalid sample rate")
        if language is not None and (not isinstance(language, str) or len(language) > 32):
            raise ValueError("invalid language")
        try:
            pcm = base64.b64decode(audio_b64.encode("ascii"), validate=True)
        except (UnicodeEncodeError, ValueError):
            raise ValueError("invalid audio encoding") from None
        if not pcm or len(pcm) > min(_MAX_TRANSCRIBE_PCM_BYTES, rate * 2 * 30):
            raise ValueError("audio out of bounds")

        cfg = replace(self.cfg, stt_language=language.strip()) if language is not None else self.cfg
        stt = make_stt(local_speech.canonical_spec(target_spec), cfg)
        t0 = time.perf_counter()
        try:
            text = await stt.transcribe(pcm, rate)
        except local_speech.LocalSpeechError as exc:
            msg = " ".join(redact.redact(str(exc)).split())[:240]
            return {"error": msg or "local speech failed"}
        elapsed_ms = max(0, round((time.perf_counter() - t0) * 1000))
        print(
            f"mic_test: reused warm brain stt={local_speech.canonical_spec(target_spec)} ms={elapsed_ms}",
            file=sys.stderr,
            flush=True,
        )
        return {"value": {"text": text, "ms": elapsed_ms, "reused_brain": True}}

    async def control(self, reader, writer, *, token=None):
        # Tracked so a brain shutdown can cancel it (cancel_control).
        task = asyncio.current_task()
        self._control_tasks.add(task)
        try:
            try:
                async with asyncio.timeout(5):
                    line = await reader.readline()
                req = json.loads(line)
                if token is not None:  # Windows loopback port: anyone local can connect
                    presented = req.pop("token", None) if isinstance(req, dict) else None
                    if not isinstance(presented, str) or not hmac.compare_digest(presented, token):
                        raise ValueError("unauthorized")
                if isinstance(req, dict) and req.get("op") == "transcribe_test":
                    result = await self._transcribe_test(req)
                elif not self.sessions:
                    result = {"offline": True}
                elif len(self.sessions) > 1:
                    raise ValueError("connect only one app for MCP control")
                else:
                    result = {"value": await next(iter(self.sessions)).call(**req)}
            except ValueError as exc:
                result = {"error": str(exc)}
            except Exception:
                result = {"error": "control request failed"}
            writer.write(json.dumps(result).encode() + b"\n")
            await writer.drain()
        finally:
            # Also on cancellation, which propagates: nothing is answered then.
            self._control_tasks.discard(task)
            writer.close()

    async def cancel_control(self) -> None:
        """Brain shutdown: cancel the control requests still running and wait
        for them to end. Without this, closing the control server waits for
        each one (Python 3.12 waits for open connections), so a request that
        waits on the app (observe before the first frame) held the shutdown
        for seconds before the app sessions closed (public #974)."""
        tasks = [t for t in self._control_tasks if t is not asyncio.current_task() and not t.done()]
        for t in tasks:
            t.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)


async def _close_windows_control(server, path):
    # A reader may still have the endpoint open on Windows. Report the
    # filesystem error, but never leave the loopback listener running (#1253).
    try:
        if path is not None:
            path.unlink(missing_ok=True)
    finally:
        server.close()
        await server.wait_closed()


class _WindowsControl:
    """Loopback control server plus its endpoint file, removed on exit."""

    def __init__(self, server, path):
        self.server = server
        self.path = path

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc):
        await _close_windows_control(self.server, self.path)
        return False


async def _start_windows_control(hub, path):
    token = secrets.token_hex(32)
    server = await asyncio.start_server(
        lambda r, w: hub.control(r, w, token=token), "127.0.0.1", 0, limit=_CONTROL_LINE_LIMIT
    )
    path = Path(path)
    tmp = None
    try:
        fd, name = tempfile.mkstemp(dir=str(path.parent), prefix=path.name + ".", suffix=".tmp")
        tmp = Path(name)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps({"port": server.sockets[0].getsockname()[1], "token": token}))
        os.replace(tmp, path)
    except BaseException:
        await _close_windows_control(server, tmp)
        raise
    return _WindowsControl(server, path)


class _ProbeFilter(logging.Filter):
    """Drop websockets' "opening handshake failed" traceback when the peer was
    only checking the port: the macOS app connects and closes to see whether a
    brain is listening, and plain HTTP clients send `Connection: close`. Any
    other handshake failure keeps its traceback."""

    def filter(self, record: logging.LogRecord) -> bool:
        if record.getMessage() != "opening handshake failed" or not record.exc_info:
            return True
        exc = record.exc_info[1]
        probe = isinstance(exc, InvalidUpgrade) or (
            isinstance(exc, InvalidMessage) and isinstance(exc.__cause__, EOFError)
        )
        return not probe


def ws_logger() -> logging.Logger:
    log = logging.getLogger("freefall.server.ws")
    if not any(isinstance(f, _ProbeFilter) for f in log.filters):
        log.addFilter(_ProbeFilter())
    return log


async def serve(host, port, cfg, on_ready=None, owner_token=_UNSET):
    token = take_owner_token() if owner_token is _UNSET else owner_token
    hub = Hub(cfg, owner_token=token)
    path = socket_path(port)
    async with listen(hub.websocket, host, port, max_size=8 << 20, origins=[None], logger=ws_logger()):
        if sys.platform == "win32":
            control = await _start_windows_control(hub, path)
        else:
            control = await asyncio.start_unix_server(hub.control, path, limit=_CONTROL_LINE_LIMIT)
        async with control:
            try:
                # Both sockets are bound now. Only here may callers claim the
                # brain is listening: printing that before bind raced a second
                # brain into the same port, which then died "already in use"
                # while its log claimed it was up.
                if on_ready is not None:
                    on_ready()
                await asyncio.Future()
            finally:
                # Before the control server closes: it would wait for them.
                await hub.cancel_control()
