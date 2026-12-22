"""OpenAI Realtime backend for the always-on session (gpt-realtime-2.1).

One persistent WebSocket with server VAD (manual turns for spoken replies), audio
in at 24 kHz, screen frames as still `input_image` conversation items, and
function calling. Realtime has no video input, so every frame is a separate
image item that stays in the context: we send changed regions when they are
small and delete old image items so the 128K context does not fill up.
"""

from __future__ import annotations

import asyncio
import base64
import binascii
import json
import ssl
import time
from typing import Any, AsyncIterator, Sequence

from urllib.parse import urlsplit, urlunsplit

import certifi
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosed

from ..config import check_base_url, realtime_ws_url, ws_proxy
from ..providers.base import ProviderError
from ..types import Frame, ToolSpec
from .base import LiveEvent, Usage
from .turns import SpokenTurns


def usage_from(u: dict[str, Any]) -> Usage:
    i = u.get("input_token_details") or {}
    o = u.get("output_token_details") or {}
    out = Usage(
        in_text=int(i.get("text_tokens") or 0),
        in_audio=int(i.get("audio_tokens") or 0),
        in_image=int(i.get("image_tokens") or 0),
        out_text=int(o.get("text_tokens") or 0),
        out_audio=int(o.get("audio_tokens") or 0),
    )
    if not i and u.get("input_tokens"):
        out.in_text = int(u["input_tokens"])
    if not o and u.get("output_tokens"):
        out.out_text = int(u["output_tokens"])
    return out


class OpenAIRealtimeBackend:
    max_fps = 0.5  # every image is a separate item billed on each reply
    audio_rate = 24_000
    prefers_crops = True
    keep_images = 2
    vendor = "openai"
    allow_unauthenticated = False
    accept_missing_status = False
    function_call_event = "response.output_item.done"
    extra_function_call_events: tuple[str, ...] = ()
    text_delta_events: tuple[str, ...] = ("response.output_text.delta", "response.output_audio_transcript.delta")
    audio_delta_events: tuple[str, ...] = ("response.output_audio.delta",)

    def __init__(
        self,
        model: str = "gpt-realtime-2.1",
        *,
        api_key: str | None,
        base_url: str = "https://api.openai.com/v1",
        silence_ms: int = 300,
        speak: bool = False,
        transcribe: str | None = "gpt-4o-mini-transcribe",
    ):
        clean_key = (api_key or "").strip() or None
        if not clean_key and not self.allow_unauthenticated:
            raise ProviderError(f"no {self.vendor} API key")
        self.model = model
        self.name = (
            f"{self.vendor}-realtime:{model}" if not self.vendor.endswith("-realtime") else f"{self.vendor}:{model}"
        )
        self._key = clean_key
        self.base_url = base_url.rstrip("/")
        self.silence_ms = silence_ms
        self.speak = speak
        self.transcribe = transcribe
        self._ws = None
        self._cm = None
        self._lock = asyncio.Lock()
        self._images: list[str] = []
        self._crops_since_full = 0
        self._seq = 0
        self.frames_sent = 0
        self.reconnects = 0
        self._turns = SpokenTurns() if speak and self.vendor == "openai" else None
        self._response_active = False
        self._pending_response_create = False
        self._pending_tools: set[str] = set()

    def url(self) -> str:
        return realtime_ws_url(self.base_url, self.model)

    def session_update(self, system: str, tools: Sequence[ToolSpec]) -> dict:
        audio_in: dict[str, Any] = {
            "format": {"type": "audio/pcm", "rate": 24000},
            "turn_detection": {
                "type": "server_vad",
                "silence_duration_ms": self.silence_ms,
                "create_response": True,
                "interrupt_response": True,
            },
        }
        if self._turns is not None:
            audio_in["noise_reduction"] = {"type": "far_field"}
            # Keep speech detection, but only Freefall may start a spoken turn.
            audio_in["turn_detection"].update(
                threshold=0.6,
                silence_duration_ms=max(550, self.silence_ms),
                create_response=False,
                interrupt_response=False,
            )
        if self.transcribe:
            audio_in["transcription"] = {"model": self.transcribe}
        session: dict[str, Any] = {
            "type": "realtime",
            "instructions": system,
            "output_modalities": ["audio"] if self.speak else ["text"],
            "audio": {"input": audio_in},
            "tools": [
                {"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters}
                for t in tools
            ],
            "tool_choice": "auto",
        }
        update = {"type": "session.update", "session": session}
        if self._turns is not None:
            update["event_id"] = "freefall_voice_setup"
        return update

    async def connect(self, system: str, tools: Sequence[ToolSpec]) -> None:
        url = self.url()
        ssl_ctx = ssl.create_default_context(cafile=certifi.where()) if url.lower().startswith("wss://") else None
        headers = {"Authorization": f"Bearer {self._key}"} if self._key else None
        self._cm = connect(
            url,
            ssl=ssl_ctx,
            additional_headers=headers,
            max_size=16 << 20,
            proxy=ws_proxy(url),
        )
        self._ws = await self._cm.__aenter__()
        try:
            await self._send(self.session_update(system, tools))
        except BaseException:
            await self.close()
            raise
        self._images.clear()
        self._crops_since_full = 0
        self._pending_tools.clear()
        self.prefers_crops = False  # no full screen in the new conversation yet

    async def _send(self, payload: dict) -> None:
        async with self._lock:
            ws = self._ws
            if ws is None:
                raise ProviderError("Realtime WebSocket is not connected")
            # Speech may have started while an image occupied the socket.
            if payload["type"] == "input_audio_buffer.append" and not self.accepts_mic():
                return
            await ws.send(json.dumps(payload))

    def accepts_mic(self) -> bool:
        return self._turns is None or self._turns.listening(time.monotonic())

    async def send_audio(self, pcm: bytes, rate: int) -> None:
        from .base import resample_pcm16

        audio = resample_pcm16(pcm, rate, 24000)
        if self._turns is not None:
            if not self.accepts_mic():
                return
            if not self._turns.has_input and any(audio):
                self._turns.has_input = True
        await self._send({"type": "input_audio_buffer.append", "audio": base64.b64encode(audio).decode()})

    def image_content(self, frame: Frame) -> dict:
        return {"type": "input_image", "image_url": f"data:{frame.mime};base64,{frame.b64()}"}

    async def send_frame(self, frame: Frame, note: str = "") -> bool:
        crop = "crop" in frame.meta
        if crop and (not self._images or not self.prefers_crops):
            return False
        self._seq += 1
        item_id = f"img_{self._seq:06d}"
        content = [self.image_content(frame)]
        if note:
            content.insert(0, {"type": "input_text", "text": note})
        await self._send(
            {
                "type": "conversation.item.create",
                "item": {"id": item_id, "type": "message", "role": "user", "content": content},
            }
        )
        # Crops are relative to the previous update. Keep the whole chain
        # from its full screen, then replace it with a fresh full screen.
        rebase = self._crops_since_full > 0 and not crop
        while self._images and (rebase or len(self._images) >= self.keep_images):
            index = -1 if rebase else 0  # retire dependent crops before their base
            await self._send({"type": "conversation.item.delete", "item_id": self._images[index]})
            self._images.pop(index)
        self._images.append(item_id)
        self._crops_since_full = self._crops_since_full + 1 if crop else 0
        self.prefers_crops = self._crops_since_full + 1 < self.keep_images
        self.frames_sent += 1
        return True

    async def _respond(self) -> None:
        if self._turns is None:
            if self._response_active or self._pending_tools:
                self._pending_response_create = True
                return
            self._pending_response_create = False
            self._response_active = True
            await self._send({"type": "response.create"})
            return
        request = {"type": "response.create"}
        self._turns.begin()
        self._seq += 1
        request["event_id"] = f"freefall_voice_turn_{self._seq}"
        await self._send(request)

    async def send_text(self, text: str) -> None:
        await self._send(
            {
                "type": "conversation.item.create",
                "item": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]},
            }
        )
        if self.accepts_mic():
            await self._respond()

    async def send_tool_result(self, call_id: str, name: str, result: dict) -> None:
        await self._send(
            {
                "type": "conversation.item.create",
                "item": {"type": "function_call_output", "call_id": call_id, "output": json.dumps(result)},
            }
        )
        # A stopped tool must not start another spoken turn during teardown.
        cancelled = result.get("cancelled") is True
        if self._turns is None:
            self._pending_tools.discard(call_id)
            if not cancelled:
                await self._respond()
        else:
            self._turns.tool_finished(call_id, cancelled)
            if self._turns.needs_continuation():
                await self._respond()

    async def events(self) -> AsyncIterator[LiveEvent]:
        cancelled_responses: dict[str, None] = {}
        seen_calls: dict[str, None] = {}
        while True:
            try:
                raw = await self._ws.recv()
            except ConnectionClosed as exc:
                code = exc.rcvd.code if exc.rcvd is not None else None
                yield LiveEvent("error", text=f"closed ({code})")
                yield LiveEvent("closed")
                return
            if isinstance(raw, bytes):
                continue
            try:
                ev = json.loads(raw)
            except (ValueError, TypeError):
                continue
            if not isinstance(ev, dict):
                continue
            kind = ev.get("type", "")
            turns = self._turns
            if turns is not None and kind == "session.updated":
                sess = ev.get("session") if isinstance(ev.get("session"), dict) else {}
                audio_cfg = sess.get("audio") if isinstance(sess.get("audio"), dict) else {}
                audio_in_cfg = audio_cfg.get("input") if isinstance(audio_cfg.get("input"), dict) else {}
                td = audio_in_cfg.get("turn_detection")
                settings = td if isinstance(td, dict) else {}
                if settings.get("create_response") is not False or settings.get("interrupt_response") is not False:
                    yield LiveEvent("error", text="OpenAI did not enable manual voice turns")
                    yield LiveEvent("closed")
                    return
            elif kind == "response.created":
                if turns is not None and not turns.responding:
                    yield LiveEvent("error", text="Unexpected automatic voice response")
                    yield LiveEvent("closed")
                    return
                self._response_active = True
            elif kind in self.text_delta_events or kind in self.audio_delta_events:
                response_id = ev.get("response_id")
                if isinstance(response_id, str) and response_id in cancelled_responses:
                    continue
                if kind in self.text_delta_events:
                    delta = ev.get("delta")
                    yield LiveEvent("transcript_out", text=delta if isinstance(delta, str) else "")
                else:
                    try:
                        raw_audio = ev.get("delta")
                        if not isinstance(raw_audio, str):
                            continue
                        audio = base64.b64decode(raw_audio)
                    except (binascii.Error, ValueError, TypeError):
                        continue
                    if turns is not None:
                        turns.playback(len(audio), time.monotonic())
                    yield LiveEvent("audio_out", audio=audio)
            elif kind == "conversation.item.input_audio_transcription.delta":
                delta = ev.get("delta")
                yield LiveEvent("transcript_in", text=delta if isinstance(delta, str) else "")
            elif kind == "conversation.item.input_audio_transcription.completed":
                transcript = ev.get("transcript")
                yield LiveEvent("transcript_in", text=transcript if isinstance(transcript, str) else "", final=True)
            elif kind == "input_audio_buffer.speech_started":
                if turns is not None:
                    turns.speech_started(str(ev.get("item_id") or ""), time.monotonic())
                yield LiveEvent("activity", active=True)
            elif kind == "input_audio_buffer.speech_stopped":
                yield LiveEvent("activity", active=False)
            elif kind == "input_audio_buffer.committed":
                if turns is not None and turns.accept(str(ev.get("item_id") or ""), time.monotonic()):
                    await self._respond()
            elif kind == self.function_call_event or kind in self.extra_function_call_events:
                if kind == "response.output_item.done":
                    # The argument stream can end even when the call is interrupted.
                    item = ev.get("item")
                    if not isinstance(item, dict):
                        continue
                    ev = item
                    status_ok = ev.get("status") == "completed" or (
                        self.accept_missing_status and ev.get("status") is None
                    )
                    if ev.get("type") != "function_call" or not status_ok:
                        continue
                call_id = str(ev.get("call_id") or "")
                if call_id:
                    if call_id in seen_calls:
                        continue
                    seen_calls[call_id] = None
                    if len(seen_calls) > 256:
                        del seen_calls[next(iter(seen_calls))]
                raw_args = ev.get("arguments")
                if isinstance(raw_args, dict):
                    args = raw_args
                else:
                    try:
                        args = json.loads(raw_args or "{}")
                    except (ValueError, TypeError):
                        args = {"_raw": raw_args}
                if not isinstance(args, dict):
                    args = {"_raw": args}
                if turns is not None:
                    turns.tool_started(call_id)
                elif call_id:
                    self._pending_tools.add(call_id)
                name = ev.get("name")
                yield LiveEvent("tool_call", call_id=call_id, name=name if isinstance(name, str) else "", args=args)
            elif kind == "response.done":
                self._response_active = False
                resp = ev.get("response")
                if not isinstance(resp, dict):
                    resp = {}
                status = resp.get("status")
                if turns is not None:
                    turns.done(status if isinstance(status, str) else "", time.monotonic())
                    if turns.needs_continuation():
                        await self._respond()
                if not isinstance(status, str) or not status:
                    if not self.accept_missing_status:
                        yield LiveEvent("error", text="Realtime response missing status")
                elif status == "cancelled":
                    response_id = resp.get("id")
                    if isinstance(response_id, str) and response_id:
                        cancelled_responses[response_id] = None
                        if len(cancelled_responses) > 256:
                            del cancelled_responses[next(iter(cancelled_responses))]
                    yield LiveEvent("interrupted")
                elif status in ("failed", "incomplete"):
                    # The session stays open. Report the outcome without the
                    # provider's free-form details, then finish this turn.
                    yield LiveEvent("error", text=f"Realtime response: {status}")
                if resp.get("usage"):
                    yield LiveEvent("usage", usage=usage_from(resp["usage"]))
                yield LiveEvent("turn_complete")
                if turns is None and self._pending_response_create and not self._pending_tools:
                    await self._respond()
            elif kind == "error":
                self._response_active = False
                raw_err = ev.get("error")
                err = raw_err if isinstance(raw_err, dict) else {"message": str(raw_err) if raw_err else "error"}
                event_id = str(err.get("event_id") or "")
                closing = turns is not None and event_id.startswith("freefall_voice_")
                if turns is not None and turns.responding and not closing:
                    # Release half-duplex mic gate when a response.create fails without response.done.
                    turns.done("failed", time.monotonic())
                yield LiveEvent("error", text=str(err.get("code") or err.get("message") or "error"))
                if closing:
                    yield LiveEvent("closed")
                    return

    async def close(self) -> None:
        self._response_active = False
        self._pending_response_create = False
        self._pending_tools.clear()
        if self._turns is not None:
            self._turns = SpokenTurns()
        cm, self._cm, self._ws = self._cm, None, None
        if cm is not None:
            try:
                await cm.__aexit__(None, None, None)
            except Exception:
                pass


_SENSITIVE_QUERY_KEYS = frozenset({"api_key", "apikey", "key", "token", "access_token", "secret"})


def _normalize_custom_realtime_base(base_url: str) -> str:
    """Normalize a self-hosted OpenAI Realtime base URL (for example vLLM-Omni).

    Strips accidental `/chat/completions`, defaults a bare `scheme://host[:port]`
    to `/v1`, drops any accidental credential query parameters, and preserves
    explicit paths (`/v1/realtime`, `/api-ws/v1/realtime`) and safe query
    parameters (for example `?duplex=1`).
    """
    from urllib.parse import parse_qsl, urlencode

    parts = urlsplit(base_url.strip())
    path = parts.path.rstrip("/")
    if path.lower().endswith("/chat/completions"):
        path = path[: -len("/chat/completions")].rstrip("/")
    if not path:
        path = "/v1"
    safe_query = urlencode(
        [(k, v) for k, v in parse_qsl(parts.query, keep_blank_values=False) if k.lower() not in _SENSITIVE_QUERY_KEYS]
    )
    return urlunsplit((parts.scheme, parts.netloc, path, safe_query, ""))


class CustomRealtimeBackend(OpenAIRealtimeBackend):
    """Self-hosted / private OpenAI-compatible Realtime server (vLLM-Omni, MiniCPM-o, Qwen3-Omni).

    Accepts optional authentication (for loopback/LAN servers without `--api-key`),
    sends full frames (no OpenAI-specific diff crops), omits OpenAI's proprietary
    `gpt-4o-mini-transcribe` request, and handles both GA and beta Realtime event names
    with `call_id` tool deduplication.
    """

    max_fps = 1.0
    prefers_crops = False
    keep_images = 2
    vendor = "custom-realtime"
    allow_unauthenticated = True
    accept_missing_status = True
    function_call_event = "response.output_item.done"
    extra_function_call_events = ("response.function_call_arguments.done",)
    text_delta_events = (
        *OpenAIRealtimeBackend.text_delta_events,
        "response.text.delta",
        "response.audio_transcript.delta",
    )
    audio_delta_events = (*OpenAIRealtimeBackend.audio_delta_events, "response.audio.delta")

    def __init__(
        self,
        model: str,
        *,
        api_key: str | None = None,
        base_url: str,
        silence_ms: int = 300,
        speak: bool = False,
        transcribe: str | None = None,
    ):
        clean_model = (model or "").strip()
        if not clean_model:
            raise ProviderError("custom-realtime requires a model name (set Live model in Settings > Voice)")
        clean_url = (base_url or "").strip()
        if not clean_url:
            raise ProviderError(
                "no base URL for custom-realtime (set Live API URL in Settings > Voice or FREEFALL_LIVE_BASE_URL)"
            )
        check_base_url("custom-realtime", clean_url, allow_ws=True)
        super().__init__(
            clean_model,
            api_key=api_key,
            base_url=clean_url,
            silence_ms=silence_ms,
            speak=speak,
            transcribe=transcribe,
        )

    def url(self) -> str:
        return realtime_ws_url(_normalize_custom_realtime_base(self.base_url), self.model)

    async def send_frame(self, frame: Frame, note: str = "") -> bool:
        if "crop" in frame.meta:
            return False
        ok = await super().send_frame(frame, note)
        self.prefers_crops = False  # keep full-frame mode for private Realtime servers
        return ok


def create(model: str, config, *, vendor: str = "openai", **kw) -> OpenAIRealtimeBackend:
    if vendor in ("custom-realtime", "openai-compatible"):
        has_override = getattr(config, "has_live_base_url_override", None)
        if callable(has_override) and has_override():
            base_url = config.live_base_url_for("custom-realtime")
        elif vendor == "openai-compatible":
            base_url = config.base_url("openai-compatible")
        else:
            base_url = config.base_url("custom-realtime")
        live_key_fn = getattr(config, "live_api_key", None)
        api_key = live_key_fn("custom-realtime") if callable(live_key_fn) else config.api_key("custom-realtime")
        return CustomRealtimeBackend(
            model,
            api_key=api_key,
            base_url=base_url,
            **kw,
        )
    return OpenAIRealtimeBackend(
        model or "gpt-realtime-2.1",
        api_key=config.api_key("openai"),
        base_url=config.base_url("openai") or "https://api.openai.com/v1",
        **kw,
    )
