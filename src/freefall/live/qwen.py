"""Qwen Omni realtime backend (Alibaba Model Studio, qwen3.8-omni-flash-realtime).

The DashScope realtime endpoint follows the OpenAI Realtime event shape
(session.update, input_audio_buffer.append, response.*), with documented
differences handled here:

- images go in with `input_image_buffer.append` (base64 JPEG, at most
  256 KB after encoding, <= 1920x1080, only after non-empty audio has been
  appended on the current socket), not as conversation items;
- incremental text/transcript/audio deltas may arrive under Qwen's event names
  (`response.text.delta`, `response.audio_transcript.delta`, `response.audio.delta`)
  as well as OpenAI's names;
- auth is `Authorization: Bearer $DASHSCOPE_API_KEY` against
  wss://dashscope-intl.aliyuncs.com/api-ws/v1/realtime (Singapore; use
  dashscope.aliyuncs.com for mainland China via `base_urls.dashscope`).

Function calling on the realtime Omni models was not confirmed in the docs we
read. If the model never calls tools, use Gemini Live or OpenAI Realtime.
See the Live mode section of the README.
"""

from __future__ import annotations

import asyncio
import base64
import json
import os
import time
from io import BytesIO
from typing import Callable, Sequence

from PIL import Image

from ..config import qwen_realtime_base_url, realtime_ws_url, split_spec
from ..providers.base import ProviderError
from ..types import Frame, ToolSpec
from .openai import OpenAIRealtimeBackend

DEFAULT_BASE_URL = "https://dashscope-intl.aliyuncs.com/api-ws/v1"
DEFAULT_MODEL = "qwen3.8-omni-flash-realtime"

# https://www.alibabacloud.com/help/en/model-studio/client-events
# Four base64 characters per three bytes. Use decimal KB so padding fits too.
MAX_JPEG_BYTES = 256_000 // 4 * 3


def _fits_screen(frame: Frame) -> bool:
    return max(frame.width, frame.height) <= 1920 and min(frame.width, frame.height) <= 1080


def _fit_jpeg(image: Image.Image) -> bytes | None:
    # Keep the original pixel space for draw and the full-quality frame for
    # local grounding. Never crop, resize, or truncate a JPEG to make it fit.
    for quality in (65, 45, 35, 20, 10):
        buf = BytesIO()
        try:
            image.save(buf, format="JPEG", quality=quality, optimize=True)
        except OSError:
            return None  # Skip this frame and use the same retry delay as an oversized JPEG.
        if buf.tell() <= MAX_JPEG_BYTES:
            return buf.getvalue()
    return None


class QwenOmniBackend(OpenAIRealtimeBackend):
    max_fps = burst_fps = 1.0
    audio_rate = 16_000
    prefers_crops = False
    vendor = "qwen"
    function_call_event = "response.function_call_arguments.done"
    text_delta_events = (
        *OpenAIRealtimeBackend.text_delta_events,
        "response.text.delta",
        "response.audio_transcript.delta",
    )
    audio_delta_events = (*OpenAIRealtimeBackend.audio_delta_events, "response.audio.delta")

    def __init__(
        self,
        model: str = DEFAULT_MODEL,
        *,
        api_key: str | None,
        base_url: str = DEFAULT_BASE_URL,
        silence_ms: int = 300,
        speak: bool = False,
        transcribe: str | None = "gummy-realtime-v1",
    ):
        super().__init__(
            model or DEFAULT_MODEL,
            api_key=api_key,
            base_url=base_url or DEFAULT_BASE_URL,
            silence_ms=silence_ms,
            speak=speak,
            transcribe=transcribe,
        )
        # live.state reports this name; inherited "qwen-realtime" is not a Live provider spec (#2486).
        self.name = f"qwen:{self.model}"
        self._audio_started = False
        self._retry_encode_at = 0.0

    async def connect(self, system: str, tools: Sequence[ToolSpec]) -> None:
        self._audio_started = False
        self._retry_encode_at = 0.0
        await super().connect(system, tools)

    def url(self) -> str:
        return realtime_ws_url(self.base_url, self.model)

    def session_update(self, system: str, tools) -> dict:
        session = {
            "modalities": ["text", "audio"] if self.speak else ["text"],
            "instructions": system,
            "input_audio_format": "pcm16",
            "turn_detection": {"type": "server_vad", "silence_duration_ms": self.silence_ms},
            "input_audio_transcription": {"model": "gummy-realtime-v1"},
        }
        if tools:
            session["tools"] = [
                {"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters}
                for t in tools
            ]
        return {"type": "session.update", "session": session}

    async def send_audio(self, pcm: bytes, rate: int) -> None:
        from .base import resample_pcm16

        if not pcm:
            return
        ws = self._ws
        if ws is None:
            raise ProviderError("Realtime WebSocket is not connected")
        audio = base64.b64encode(resample_pcm16(pcm, rate, 16000)).decode()
        async with self._lock:
            if self._ws is None:
                raise ProviderError("Realtime WebSocket is not connected")
            if self._ws is not ws:
                return  # Never send queued audio into a different session.
            await ws.send(json.dumps({"type": "input_audio_buffer.append", "audio": audio}))
            if self._ws is ws:
                self._audio_started = True

    def can_send_screen(self, frame: Frame) -> bool:
        """Cheap check for the frame pump, also used by direct callers."""
        if self._ws is None:
            raise ProviderError("Realtime WebSocket is not connected")
        if not self._audio_started or not _fits_screen(frame):
            return False
        # During encoder backoff, skip decoding only frames that need recompression.
        return len(frame.jpeg) <= MAX_JPEG_BYTES or time.monotonic() >= self._retry_encode_at

    async def send_frame(self, frame: Frame, note: str = "") -> bool:
        return await self.send_screen(frame, None, lambda _: False)

    async def send_screen(self, frame: Frame, image: Image.Image | None, held: Callable[[Frame], bool]) -> bool:
        if not self.can_send_screen(frame):
            return False
        ws = self._ws
        jpeg = frame.jpeg
        if len(jpeg) > MAX_JPEG_BYTES:
            if image is None:
                return False
            fitted = await asyncio.to_thread(_fit_jpeg, image)
            if self._ws is not ws:
                return False
            if fitted is None:
                # A failed send does not advance the pump's pacing clock.
                self._retry_encode_at = time.monotonic() + 1 / self.max_fps
                return False
            jpeg = fitted

        async with self._lock:
            # Sharing may have paused and resumed while encoding or waiting
            # for an audio write. Check the original frame's generation here.
            if self._ws is not ws or held(frame):
                return False
            await ws.send(json.dumps({"type": "input_image_buffer.append", "image": base64.b64encode(jpeg).decode()}))
        self.frames_sent += 1
        return True

    async def close(self) -> None:
        self._audio_started = False
        self._retry_encode_at = 0.0
        await super().close()


def _is_qwen_stt(config) -> bool:
    return split_spec(getattr(config, "stt", ""))[0] in {"qwen", "dashscope"}


def _resolve_base_url(config) -> str:
    has_live_override = getattr(config, "has_live_base_url_override", None)
    if callable(has_live_override) and has_live_override():
        return qwen_realtime_base_url(config.live_base_url_for("dashscope"))
    explicit = config.base_url("dashscope")
    if explicit:
        return qwen_realtime_base_url(explicit)
    has_override = getattr(config, "has_stt_base_url_override", None)
    if _is_qwen_stt(config) and callable(has_override) and has_override():
        return qwen_realtime_base_url(config.stt_base_url_for("qwen"))
    return DEFAULT_BASE_URL


def _resolve_api_key(config) -> str | None:
    if (os.environ.get("FREEFALL_LIVE_API_KEY") or "").strip():
        live_key = getattr(config, "live_api_key", None)
        if callable(live_key):
            return live_key("dashscope")
    stt_key = getattr(config, "stt_api_key", None)
    if _is_qwen_stt(config) and callable(stt_key):
        return stt_key("dashscope")
    return config.api_key("dashscope")


def create(model: str, config, **kw) -> QwenOmniBackend:
    return QwenOmniBackend(
        model or DEFAULT_MODEL,
        api_key=_resolve_api_key(config),
        base_url=_resolve_base_url(config),
        **kw,
    )
