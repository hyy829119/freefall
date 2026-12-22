"""Offline tests for Qwen/Doubao/Groq STT, Qwen Live fixes (#1184, #1254, #2486, #1339, #714),
and speech setting/runtime error handling (#1459, #2533).

No network calls, no real audio devices, synthetic placeholder keys only.
"""

from __future__ import annotations

import asyncio
import base64
import json
import random
from io import BytesIO
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

import httpx
import pytest
from PIL import Image

from freefall.audio import local_speech
from freefall.audio import stt as stt_mod
from freefall.audio.stt import (
    ArkTranscription,
    AudioTooLong,
    LocalURLError,
    MissingSTTKey,
    OpenAITranscription,
    QwenTranscription,
    loopback_url,
    make_stt,
)
from freefall.cli import main, voice_check
from freefall.config import MAX_BASE_URL_CHARS, Config, check_base_url, realtime_ws_url
from freefall.live import make_backend
from freefall.live.agent import LiveAgent
from freefall.live.base import resample_pcm16
from freefall.live.openai import OpenAIRealtimeBackend
from freefall.live.qwen import MAX_JPEG_BYTES, QwenOmniBackend
from freefall.providers import get_provider
from freefall.providers.base import Message
from freefall.server.session import Session, SpeechSetting
from freefall.types import Frame

TEST_KEY = "test-placeholder-key"
VOICED = b"\x00\x10\x00\xf0" * 800


def _fake_http_client(handler):
    return httpx.AsyncClient(transport=httpx.MockTransport(handler))


# ------------------------------------------------------------------ Qwen / Doubao / Groq STT


def test_qwen_asr_transcribes_with_data_uri_and_asr_options(monkeypatch):
    monkeypatch.setenv("DASHSCOPE_API_KEY", TEST_KEY)
    captured = {}

    def handler(request: httpx.Request) -> httpx.Response:
        captured["url"] = str(request.url)
        captured["auth"] = request.headers.get("authorization")
        captured["body"] = json.loads(request.content)
        return httpx.Response(200, json={"choices": [{"message": {"content": "  打开设置  "}}]})

    async def run():
        async with _fake_http_client(handler) as c:
            monkeypatch.setattr(stt_mod, "client", lambda _: c)
            cfg = Config(stt="qwen:qwen3-asr-flash", stt_language="zh-CN")
            rec = make_stt(cfg.stt, cfg)
            assert isinstance(rec, QwenTranscription)
            assert rec.is_asr_model
            return await rec.transcribe(VOICED, 24000)

    assert asyncio.run(run()) == "打开设置"
    assert captured["url"] == "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
    assert captured["auth"] == f"Bearer {TEST_KEY}"
    body = captured["body"]
    assert body["model"] == "qwen3-asr-flash"
    assert body["stream"] is False
    assert body["asr_options"] == {"enable_itn": True, "language": "zh"}
    part = body["messages"][0]["content"][0]
    assert part["type"] == "input_audio"
    assert part["input_audio"]["data"].startswith("data:audio/wav;base64,UklGR")


def test_qwen_omni_disables_thinking_and_handles_list_content(monkeypatch):
    monkeypatch.setenv("FREEFALL_STT_API_KEY", TEST_KEY)
    monkeypatch.setenv(
        "FREEFALL_STT_BASE_URL", "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/chat/completions"
    )
    captured = {}

    def handler(request: httpx.Request) -> httpx.Response:
        captured["url"] = str(request.url)
        captured["body"] = json.loads(request.content)
        return httpx.Response(
            200,
            json={
                "choices": [
                    {
                        "message": {
                            "content": [
                                {"type": "text", "text": "hello "},
                                {"type": "text", "text": "world"},
                            ]
                        }
                    }
                ]
            },
        )

    async def run():
        async with _fake_http_client(handler) as c:
            monkeypatch.setattr(stt_mod, "client", lambda _: c)
            rec = make_stt("dashscope:qwen3-omni-flash", Config(stt_language="en"))
            assert isinstance(rec, QwenTranscription)
            assert not rec.is_asr_model
            return await rec.transcribe(VOICED, 16000)

    assert asyncio.run(run()) == "hello world"
    assert captured["url"] == "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/chat/completions"
    assert captured["body"]["enable_thinking"] is False
    assert "English" in captured["body"]["messages"][0]["content"]


def test_qwen_stt_errors_and_guards(monkeypatch):
    monkeypatch.delenv("DASHSCOPE_API_KEY", raising=False)
    monkeypatch.delenv("FREEFALL_STT_API_KEY", raising=False)
    rec = make_stt("qwen:", Config())
    assert isinstance(rec, QwenTranscription)
    assert rec.model == QwenTranscription.DEFAULT_MODEL
    assert rec.key_missing
    with pytest.raises(MissingSTTKey) as exc:
        asyncio.run(rec.transcribe(VOICED, 16000))
    assert exc.value.vendor_label == "Qwen"

    monkeypatch.setenv("DASHSCOPE_API_KEY", TEST_KEY)
    rec = make_stt("qwen:qwen3-asr-flash", Config())
    # Empty / odd PCM returns "" without touching HTTP.
    assert asyncio.run(rec.transcribe(b"", 16000)) == ""
    assert asyncio.run(rec.transcribe(b"\x00", 16000)) == ""
    # Audio over MAX_SECONDS raises AudioTooLong before upload.
    too_long = b"\x00\x00" * (16000 * 181)
    with pytest.raises(AudioTooLong) as long_exc:
        asyncio.run(rec.transcribe(too_long, 16000))
    assert long_exc.value.vendor_label == "Qwen"

    # Redirect, non-JSON 200, and JSON error payloads all fail cleanly.
    for resp in (
        httpx.Response(302, headers={"location": "https://other.invalid"}),
        httpx.Response(200, content=b"<html>oops</html>"),
        httpx.Response(200, json={"error": {"message": "bad audio"}}),
    ):

        async def call(r=resp):
            async with _fake_http_client(lambda _: r) as c:
                monkeypatch.setattr(stt_mod, "client", lambda _: c)
                return await rec.transcribe(VOICED, 16000)

        with pytest.raises(RuntimeError):
            asyncio.run(call())


def test_doubao_and_ark_stt_honor_dedicated_stt_overrides(monkeypatch):
    monkeypatch.delenv("ARK_API_KEY", raising=False)
    monkeypatch.setenv("FREEFALL_STT_API_KEY", TEST_KEY)
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "https://ark-proxy.example.com/api/v3/responses")

    rec = make_stt("doubao:", Config())
    assert isinstance(rec, ArkTranscription)
    assert rec.name == "doubao:doubao-seed-2-2-turbo-261215"
    assert not rec.key_missing
    assert rec.provider.base_url == "https://ark-proxy.example.com/api/v3"
    assert rec.provider._key == TEST_KEY

    line, fix = voice_check(Config(stt="doubao:doubao-seed-2-2-turbo-261215"))
    assert fix is None
    assert "ark-proxy.example.com" in line


def test_groq_stt_defaults_and_qwen_planner_think_off(monkeypatch):
    monkeypatch.setenv("GROQ_API_KEY", TEST_KEY)
    monkeypatch.delenv("FREEFALL_STT_API_KEY", raising=False)
    monkeypatch.delenv("FREEFALL_STT_BASE_URL", raising=False)
    rec = make_stt("groq:whisper-large-v3-turbo", Config())
    assert isinstance(rec, OpenAITranscription)
    assert rec.base_url == "https://api.groq.com/openai/v1"
    assert not rec.key_missing

    monkeypatch.setenv("DASHSCOPE_API_KEY", TEST_KEY)
    planner = get_provider("qwen:qwen3.7-flash", Config())
    payload = planner.payload([Message("user", "hi")], [], 200)
    assert payload["enable_thinking"] is False

    # Custom OpenAI-compatible Qwen3/Qwen4 models also disable hidden thinking by default
    # (and on explicit reasoning_effort="none"), while honoring explicit medium/high escalation.
    custom = get_provider("openai-compatible:qwen3.8-max", Config())
    assert custom.payload([Message("user", "hi")], [], 200)["enable_thinking"] is False
    assert custom.payload([Message("user", "hi")], [], 200, reasoning_effort="")["enable_thinking"] is False
    none_body = custom.payload([Message("user", "hi")], [], 200, reasoning_effort="none")
    assert none_body["enable_thinking"] is False and none_body["reasoning_effort"] == "none"
    high_body = custom.payload([Message("user", "hi")], [], 200, reasoning_effort="medium")
    assert high_body["reasoning_effort"] == "medium" and "enable_thinking" not in high_body
    # Non-Qwen custom models and bogus qwen30b/qwen40b prefixes stay untouched.
    for spec in ("openai-compatible:gpt-5", "openai-compatible:qwen30b", "openai-compatible:qwen40b"):
        other = get_provider(spec, Config())
        assert "enable_thinking" not in other.payload([Message("user", "hi")], [], 200), spec

    # Selective fallback: if a gateway rejects `reasoning_effort`, retry keeps `enable_thinking=False`;
    # if it rejects `enable_thinking`, retry keeps `reasoning_effort="none"`.
    import httpx
    from freefall.providers import _http

    async def verify_selective_fallback():
        seen_a: list[dict] = []

        def handler_reject_effort(req: httpx.Request) -> httpx.Response:
            body = json.loads(req.content)
            seen_a.append(body)
            if "reasoning_effort" in body:
                return httpx.Response(400, json={"error": {"message": "Unknown parameter: reasoning_effort"}})
            return httpx.Response(
                200,
                headers={"content-type": "text/event-stream"},
                content=b'data: {"choices":[{"delta":{"content":"done \\"ok\\"\\n"}}]}\n\ndata: [DONE]\n\n',
            )

        monkeypatch.setattr(
            _http, "client", lambda _url: httpx.AsyncClient(transport=httpx.MockTransport(handler_reject_effort))
        )
        p1 = get_provider("openai-compatible:qwen3.8-max", Config(reasoning_effort="none"))
        p1.base_url = "http://127.0.0.1:8000/v1"
        out1 = "".join([c async for c in p1.stream([Message("user", "hi")])])
        assert 'done "ok"' in out1
        assert len(seen_a) == 2
        assert seen_a[0]["reasoning_effort"] == "none" and seen_a[0]["enable_thinking"] is False
        assert "reasoning_effort" not in seen_a[1] and seen_a[1]["enable_thinking"] is False

        seen_b: list[dict] = []

        def handler_reject_enable(req: httpx.Request) -> httpx.Response:
            body = json.loads(req.content)
            seen_b.append(body)
            if "enable_thinking" in body:
                return httpx.Response(400, json={"error": {"message": "Unknown field: enable_thinking"}})
            return httpx.Response(
                200,
                headers={"content-type": "text/event-stream"},
                content=b'data: {"choices":[{"delta":{"content":"done \\"ok\\"\\n"}}]}\n\ndata: [DONE]\n\n',
            )

        monkeypatch.setattr(
            _http, "client", lambda _url: httpx.AsyncClient(transport=httpx.MockTransport(handler_reject_enable))
        )
        p2 = get_provider("openai-compatible:qwen3.8-max", Config(reasoning_effort="none"))
        p2.base_url = "http://127.0.0.1:8000/v1"
        out2 = "".join([c async for c in p2.stream([Message("user", "hi")])])
        assert 'done "ok"' in out2
        assert len(seen_b) == 2
        assert seen_b[0]["reasoning_effort"] == "none" and seen_b[0]["enable_thinking"] is False
        assert seen_b[1]["reasoning_effort"] == "none" and "enable_thinking" not in seen_b[1]

        # Localized Chinese 400 error on reasoning fields also triggers clean retry.
        seen_c: list[dict] = []

        def handler_zh_reject(req: httpx.Request) -> httpx.Response:
            body = json.loads(req.content)
            seen_c.append(body)
            if "enable_thinking" in body:
                return httpx.Response(400, json={"error": {"message": "不支持的参数"}})
            return httpx.Response(
                200,
                headers={"content-type": "text/event-stream"},
                content=b'data: {"choices":[{"delta":{"content":"done \\"ok\\"\\n"}}]}\n\ndata: [DONE]\n\n',
            )

        monkeypatch.setattr(
            _http, "client", lambda _url: httpx.AsyncClient(transport=httpx.MockTransport(handler_zh_reject))
        )
        p3 = get_provider("openai-compatible:qwen3.8-max", Config())
        p3.base_url = "http://127.0.0.1:8000/v1"
        out3 = "".join([c async for c in p3.stream([Message("user", "hi")])])
        assert 'done "ok"' in out3
        assert len(seen_c) == 2
        assert seen_c[0]["enable_thinking"] is False and "enable_thinking" not in seen_c[1]

    asyncio.run(verify_selective_fallback())


def test_custom_openapi_key_env_priority_and_redaction(monkeypatch):
    from freefall import redact

    custom_secret = "test-custom-key-" + "0" * 10
    compat_secret = "test-compat-key-" + "0" * 10
    monkeypatch.delenv("CUSTOM_OPENAPI_KEY", raising=False)
    monkeypatch.setenv("OPENAI_COMPATIBLE_API_KEY", compat_secret)
    assert Config().api_key("openai-compatible") == compat_secret

    monkeypatch.setenv("CUSTOM_OPENAPI_KEY", custom_secret)
    assert Config().api_key("openai-compatible") == custom_secret
    assert Config().api_key_source("openai-compatible") == "CUSTOM_OPENAPI_KEY"
    assert custom_secret not in redact.redact(f"provider echoed {custom_secret}")


# ------------------------------------------------------------------ Qwen Live PRs (#1184, #1254, #2486, #1339, #714)


def test_qwen_live_decodes_qwen_delta_events_and_skips_cancelled_and_bad_b64():
    async def run():
        backend = QwenOmniBackend(api_key="fake")
        pcm = b"\x01\x02\x03\x04"
        messages = [
            json.dumps({"type": "response.text.delta", "response_id": "r1", "delta": "hi "}),
            json.dumps({"type": "response.audio_transcript.delta", "response_id": "r1", "delta": "there"}),
            json.dumps({"type": "response.audio.delta", "response_id": "r1", "delta": base64.b64encode(pcm).decode()}),
            json.dumps({"type": "response.audio.delta", "response_id": "r1", "delta": "%%%not-base64%%%"}),
            json.dumps({"type": "response.done", "response": {"id": "r2", "status": "cancelled"}}),
            json.dumps({"type": "response.text.delta", "response_id": "r2", "delta": "stale"}),
            json.dumps({"type": "response.audio.delta", "response_id": "r2", "delta": base64.b64encode(pcm).decode()}),
        ]
        it = iter(messages)

        async def recv():
            try:
                return next(it)
            except StopIteration:
                from websockets.exceptions import ConnectionClosedOK

                raise ConnectionClosedOK(None, None) from None

        backend._ws = SimpleNamespace(recv=recv)
        got = [ev async for ev in backend.events()]
        texts = [ev.text for ev in got if ev.kind == "transcript_out"]
        audios = [ev.audio for ev in got if ev.kind == "audio_out"]
        assert texts == ["hi ", "there"]
        assert audios == [pcm]
        assert any(ev.kind == "interrupted" for ev in got)

    asyncio.run(run())


@pytest.mark.parametrize(
    ("spec", "expected"),
    [
        ("qwen:fixture", "qwen:fixture"),
        ("dashscope:fixture", "qwen:fixture"),
        ("qwen-omni", "qwen:qwen3.8-omni-flash-realtime"),
        ("openai-realtime:fixture", "openai-realtime:fixture"),
    ],
)
def test_qwen_live_provider_name_is_reusable(spec, expected):
    cfg = SimpleNamespace(api_key=lambda _: "fixture", base_url=lambda _: "https://live.invalid")
    backend = make_backend(spec, cfg)
    restarted = make_backend(backend.name, cfg)
    assert restarted.name == backend.name == expected
    assert type(restarted) is type(backend)
    assert restarted.model == backend.model


def test_realtime_ws_url_maps_scheme_and_encodes_model():
    assert (
        realtime_ws_url("HTTP://127.0.0.1:8080/v1/", "org/my model")
        == "ws://127.0.0.1:8080/v1/realtime?model=org%2Fmy+model"
    )
    assert (
        realtime_ws_url("HTTPS://dashscope-intl.aliyuncs.com/api-ws/v1", "qwen3.8-omni-flash-realtime")
        == "wss://dashscope-intl.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    )
    b = OpenAIRealtimeBackend("a/b", api_key="fake", base_url="http://127.0.0.1:9000/v1")
    assert b.url() == "ws://127.0.0.1:9000/v1/realtime?model=a%2Fb"
    q = QwenOmniBackend("qwen/test", api_key="fake", base_url="http://127.0.0.1:9000/api-ws/v1")
    assert q.url() == "ws://127.0.0.1:9000/api-ws/v1/realtime?model=qwen%2Ftest"


def _screen(size=(1280, 720), *, busy=True) -> Frame:
    im = Image.new("RGB", size, "blue")
    if busy:
        im.frombytes(random.Random(42).randbytes(3 * size[0] * size[1]))
    data = BytesIO()
    im.save(data, format="JPEG", quality=70)
    return Frame(data.getvalue(), *size, t=0, seq=1)


def test_qwen_live_waits_for_audio_and_fits_jpeg_within_256kb(monkeypatch):
    class _End(Exception):
        pass

    async def pump(backend, frame, held=lambda f: False):
        ring = SimpleNamespace(newest=lambda: frame, wait_for=AsyncMock(side_effect=[frame, _End]))
        session = SimpleNamespace(ring=ring, clock=SimpleNamespace(now=lambda: 1.0), frame_hold=held)
        agent = LiveAgent(session, backend, None, None)
        try:
            await agent._frames()
        except _End:
            pass
        return agent

    async def run():
        b = QwenOmniBackend(api_key="fake")
        b._ws = AsyncMock()
        small = _screen((32, 24), busy=False)
        oversize_dim = _screen((1920, 1081), busy=False)
        busy = _screen((1280, 720), busy=True)
        assert len(busy.jpeg) > MAX_JPEG_BYTES

        decode = Mock(wraps=Image.open)
        monkeypatch.setattr(Image, "open", decode)

        # Before audio: frame is skipped without decoding.
        assert (await pump(b, small)).metrics.frames_skipped == 1
        decode.assert_not_called()

        # Non-empty audio enables images; oversized dimensions still skip before decode.
        await b.send_audio(bytes(960), 16000)
        assert (await pump(b, oversize_dim)).metrics.frames_skipped == 1
        decode.assert_not_called()

        # Busy 1280x720 frame is recompressed <= 256 KB base64 while keeping dimensions.
        agent = await pump(b, busy)
        assert agent.metrics.frames_sent == b.frames_sent == 1
        ev = json.loads(b._ws.send.await_args.args[0])
        assert ev["type"] == "input_image_buffer.append"
        assert len(ev["image"]) <= 256_000
        with Image.open(BytesIO(base64.b64decode(ev["image"], validate=True))) as im:
            assert im.format == "JPEG" and im.size == (1280, 720)

        # Held frame after encoding is not sent.
        b._ws.send.reset_mock()
        agent2 = await pump(b, small, held=lambda _: True)
        assert agent2.metrics.frames_skipped == 1
        b._ws.send.assert_not_awaited()

        # Close resets audio gate.
        await b.close()
        assert not b._audio_started

    asyncio.run(run())


def test_resample_24k_to_16k_matches_linear_reference():
    import array

    def reference(pcm: bytes) -> bytes:
        n = len(pcm) // 2
        a = array.array("h")
        a.frombytes(pcm[: n * 2])
        m = max(1, int(n * 16_000 / 24_000))
        out = array.array("h", [0]) * m
        ratio = 24_000 / 16_000
        for i in range(m):
            x = i * ratio
            j = int(x)
            f = x - j
            s0 = a[j] if j < n else a[-1]
            s1 = a[j + 1] if j + 1 < n else s0
            out[i] = int(s0 + (s1 - s0) * f)
        return out.tobytes()

    rng = random.Random(7)
    for count in (1, 2, 3, 4, 5, 6, 960):
        samples = array.array("h", (rng.randint(-32768, 32767) for _ in range(count)))
        raw = samples.tobytes()
        assert resample_pcm16(raw, 24_000, 16_000) == reference(raw)
    # Zero silence preserves exact length.
    assert resample_pcm16(bytes(2 * 960), 24_000, 16_000) == bytes(2 * 640)


# ------------------------------------------------------------------ Speech setting & runtime checks (#1459, #2533)


@pytest.mark.parametrize(
    "url",
    [
        "http://localhost:8080/v1",
        "http://192.168.1.9:8080/v1",
        "https://user:pw@127.0.0.1:8080/v1",
        "ftp://127.0.0.1:8080/v1",
    ],
)
def test_bad_local_speech_url_is_named_in_overlay(url):
    with pytest.raises(LocalURLError) as refused:
        loopback_url(url)

    async def run():
        s = Session(Config(stt="whisper-local", base_urls={"whisper-local": url}))
        s.emit = AsyncMock()
        await s.listen(VOICED)
        return s

    s = asyncio.run(run())
    s.emit.assert_awaited_once_with("error", code="audio", message="Local speech URL must be 127.0.0.1.")
    assert s.last_error == str(refused.value)


def test_unknown_speech_vendor_is_named_in_overlay():
    async def run():
        s = Session(Config(stt="opnai:whisper-1"))
        s.emit = AsyncMock()
        await s.listen(VOICED)
        return s

    s = asyncio.run(run())
    s.emit.assert_awaited_once_with("error", code="audio", message="Speech setting invalid. See Settings.")
    assert "unknown STT" in s.last_error


@pytest.mark.parametrize(
    ("module", "error"), [("numpy", ImportError), ("onnx_asr", RuntimeError), ("onnxruntime", OSError)]
)
def test_unloadable_local_speech_runtime_is_not_ready(monkeypatch, module, error, capsys):
    monkeypatch.setattr(local_speech, "python_supported", lambda: True)
    monkeypatch.setattr(local_speech, "installed", lambda spec: spec == "whisper:small")
    package = SimpleNamespace(read_text=lambda name: "pip")
    metadata = SimpleNamespace(distribution=lambda name: package)
    calls = []

    def load(name):
        calls.append(name)
        if name == module:
            raise error("private native library path")

    monkeypatch.setattr(local_speech, "importlib", SimpleNamespace(metadata=metadata, import_module=load))
    local_speech._runtime_imports.cache_clear()
    try:
        assert main(["speech-model", "status"]) == 0
        out, err = capsys.readouterr()
        assert out.startswith("needs-runtime\n")
        assert "whisper:small missing\n" in out
        assert "private native library path" not in out + err
        assert local_speech.problem("whisper:small") == local_speech.NO_RUNTIME
        assert calls.count(module) == 1
    finally:
        local_speech._runtime_imports.cache_clear()


# ------------------------------------------------------------------ WebSocket / Qwen Realtime STT


def test_stt_base_url_accepts_wss_and_enforces_length_and_cleartext_rules(monkeypatch):
    monkeypatch.delenv("FREEFALL_ALLOW_CLEARTEXT_BASE_URL", raising=False)
    monkeypatch.delenv("FREEFALL_STT_BASE_URL", raising=False)

    # wss:// and loopback ws:// are accepted for STT; remote ws:// requires cleartext opt-in.
    cfg = Config(stt_base_url="wss://dashscope.aliyuncs.com/api-ws/v1/realtime/")
    assert cfg.stt_base_url_for("qwen") == "wss://dashscope.aliyuncs.com/api-ws/v1/realtime"

    cfg_local = Config(stt_base_url="ws://127.0.0.1:8080/api-ws/v1/realtime/")
    assert cfg_local.stt_base_url_for("qwen") == "ws://127.0.0.1:8080/api-ws/v1/realtime"

    with pytest.raises(ValueError, match="cleartext ws://"):
        Config(stt_base_url="ws://10.0.0.5:8080/api-ws/v1/realtime").stt_base_url_for("qwen")

    monkeypatch.setenv("FREEFALL_ALLOW_CLEARTEXT_BASE_URL", "1")
    assert (
        Config(stt_base_url="ws://10.0.0.5:8080/api-ws/v1/realtime").stt_base_url_for("qwen")
        == "ws://10.0.0.5:8080/api-ws/v1/realtime"
    )

    # Non-WS base URLs still reject ws/wss, and oversized URLs are rejected without echoing.
    with pytest.raises(ValueError, match="http:// or https://"):
        check_base_url("openai", "wss://api.openai.com/v1")
    overlong = "https://example.com/" + "a" * MAX_BASE_URL_CHARS
    with pytest.raises(ValueError, match="too long"):
        check_base_url("stt", overlong, allow_ws=True)

    # realtime_ws_url must not duplicate an existing /realtime path suffix.
    assert (
        realtime_ws_url("wss://dashscope.aliyuncs.com/api-ws/v1/realtime", "qwen-audio-3.1-realtime-flash")
        == "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen-audio-3.1-realtime-flash"
    )

    # HTTP-only STT backends fail cleanly on wss:// instead of opaque httpx protocol errors.
    monkeypatch.setenv("GEMINI_API_KEY", TEST_KEY)
    monkeypatch.setenv("DEEPSEEK_API_KEY", TEST_KEY)
    monkeypatch.setenv("ARK_API_KEY", TEST_KEY)
    ws_cfg = Config(stt_base_url="wss://dashscope.aliyuncs.com/api-ws/v1/realtime")
    for spec in ("gemini:gemini-3.5-flash-lite", "deepseek:asr", "ark:doubao-seed-2-2-turbo-261215"):
        with pytest.raises(ValueError, match="requires an http:// or https://"):
            make_stt(spec, ws_cfg)


def _fake_ws_connector(replies: list[dict], captured: dict):
    class _FakeWS:
        def __init__(self):
            self._it = iter(replies)

        async def send(self, payload: str):
            captured.setdefault("sent", []).append(json.loads(payload))

        async def recv(self):
            try:
                return json.dumps(next(self._it))
            except StopIteration:
                from websockets.exceptions import ConnectionClosedOK

                raise ConnectionClosedOK(None, None) from None

    class _FakeCM:
        async def __aenter__(self):
            return _FakeWS()

        async def __aexit__(self, exc_type, exc, tb):
            return False

    def _connect(url, **kwargs):
        captured["url"] = url
        captured["kwargs"] = kwargs
        return _FakeCM()

    return _connect


def test_qwen_audio_realtime_flash_transcribes_over_wss(monkeypatch):
    monkeypatch.setenv("DASHSCOPE_API_KEY", TEST_KEY)
    monkeypatch.delenv("FREEFALL_STT_API_KEY", raising=False)
    monkeypatch.delenv("FREEFALL_STT_BASE_URL", raising=False)
    captured: dict = {}
    replies = [
        {"type": "session.created"},
        {"type": "response.text.delta", "delta": "打开"},
        {"type": "response.output_text.delta", "delta": "系统设置"},
        {"type": "response.done", "response": {"status": "completed"}},
    ]
    monkeypatch.setattr(stt_mod, "ws_connect", _fake_ws_connector(replies, captured))

    # Even with Qwen's default HTTP URL, picking qwen-audio-3.1-realtime-flash auto-routes to /api-ws/v1/realtime.
    rec = make_stt("qwen:qwen-audio-3.1-realtime-flash", Config(stt_language="zh"))
    assert isinstance(rec, QwenTranscription)
    assert rec.is_realtime
    assert not rec.is_asr_model
    assert rec.ws_url == "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen-audio-3.1-realtime-flash"

    text = asyncio.run(rec.transcribe(VOICED, 24000))
    assert text == "打开系统设置"
    assert captured["url"] == rec.ws_url
    assert captured["kwargs"]["ssl"] is not None
    assert captured["kwargs"]["additional_headers"]["Authorization"] == f"Bearer {TEST_KEY}"
    assert captured["kwargs"]["additional_headers"]["OpenAI-Beta"] == "realtime=v1"
    sent = captured["sent"]
    assert sent[0]["type"] == "session.update"
    assert sent[0]["session"]["input_audio_format"] == "pcm16"
    assert sent[0]["session"]["turn_detection"] is None
    assert any(m["type"] == "input_audio_buffer.append" for m in sent)
    assert sent[-2] == {"type": "input_audio_buffer.commit"}
    assert sent[-1] == {"type": "response.create", "response": {"modalities": ["text"]}}


def test_qwen_asr_realtime_uses_workspace_wss_and_session_finish(monkeypatch):
    monkeypatch.setenv("FREEFALL_STT_API_KEY", TEST_KEY)
    monkeypatch.setenv(
        "FREEFALL_STT_BASE_URL",
        "wss://ws-demo.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime",
    )
    captured: dict = {}
    replies = [
        {"type": "session.created"},
        {"type": "conversation.item.input_audio_transcription.text", "text": "你好", "stash": "世界"},
        {"type": "conversation.item.input_audio_transcription.completed", "transcript": "你好世界"},
        {"type": "session.finished"},
    ]
    monkeypatch.setattr(stt_mod, "ws_connect", _fake_ws_connector(replies, captured))

    rec = make_stt("qwen:qwen3-asr-flash-realtime", Config(stt_language="zh-CN"))
    assert isinstance(rec, QwenTranscription)
    assert rec.is_realtime and rec.is_asr_model
    assert rec.ws_url == "wss://ws-demo.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime?model=qwen3-asr-flash-realtime"
    assert asyncio.run(rec.transcribe(VOICED, 16000)) == "你好世界"
    sent = captured["sent"]
    assert sent[0]["session"]["input_audio_format"] == "pcm"
    assert sent[0]["session"]["sample_rate"] == 16000
    assert sent[0]["session"]["input_audio_transcription"] == {"language": "zh"}
    assert sent[-2] == {"type": "input_audio_buffer.commit"}
    assert sent[-1] == {"type": "session.finish"}


def test_openai_compatible_loopback_ws_skips_ssl_and_proxy_and_errors_are_sanitized(monkeypatch):
    monkeypatch.delenv("FREEFALL_STT_API_KEY", raising=False)
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "ws://127.0.0.1:8080/api-ws/v1/realtime")
    captured: dict = {}
    replies = [
        {"type": "response.text.delta", "delta": "open browser"},
        {"type": "response.done", "response": {"status": "completed"}},
    ]
    monkeypatch.setattr(stt_mod, "ws_connect", _fake_ws_connector(replies, captured))

    rec = make_stt("openai-compatible:qwen-audio-3.1-realtime-flash", Config())
    assert isinstance(rec, OpenAITranscription)
    assert rec.is_realtime
    assert asyncio.run(rec.transcribe(VOICED, 16000)) == "open browser"
    assert captured["kwargs"]["ssl"] is None
    assert captured["kwargs"]["proxy"] is None

    # Error events redact any echoed key tokens.
    secret = "sk-test-secret-token-1234567890"
    err_replies = [{"type": "error", "error": {"message": f"invalid key {secret}"}}]
    monkeypatch.setattr(stt_mod, "ws_connect", _fake_ws_connector(err_replies, {}))
    with pytest.raises(RuntimeError) as exc:
        asyncio.run(rec.transcribe(VOICED, 16000))
    assert secret not in str(exc.value)


def test_qwen_live_reuses_qwen_stt_url_and_key_without_cross_vendor_leak(monkeypatch):
    monkeypatch.delenv("FREEFALL_DASHSCOPE_BASE_URL", raising=False)
    monkeypatch.delenv("DASHSCOPE_API_KEY", raising=False)
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "wss://cn-beijing.maas.qianwenaiapi.com/api-ws/v1/realtime")
    monkeypatch.setenv("FREEFALL_STT_API_KEY", "stt-qwen-key")

    # When STT is Qwen, Qwen Live reuses the Qwen STT WebSocket URL and dedicated voice key.
    cfg = Config(stt="qwen:qwen3.8-omni-flash-realtime")
    backend = make_backend("qwen:qwen3.8-omni-flash-realtime", cfg)
    assert isinstance(backend, QwenOmniBackend)
    assert backend._key == "stt-qwen-key"
    assert (
        backend.url() == "wss://cn-beijing.maas.qianwenaiapi.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    )

    # HTTP compatible-mode Qwen STT URL is remapped to wss://.../api-ws/v1/realtime for Live.
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "https://cn-beijing.maas.qianwenaiapi.com/compatible-mode/v1")
    backend_http = make_backend("qwen:qwen3.8-omni-flash-realtime", cfg)
    assert (
        backend_http.url()
        == "wss://cn-beijing.maas.qianwenaiapi.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    )

    # Explicit FREEFALL_DASHSCOPE_BASE_URL takes precedence over FREEFALL_STT_BASE_URL.
    monkeypatch.setenv("FREEFALL_DASHSCOPE_BASE_URL", "wss://dashscope.aliyuncs.com/api-ws/v1/realtime")
    backend_explicit = make_backend("qwen:qwen3.8-omni-flash-realtime", cfg)
    assert backend_explicit.url() == "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    monkeypatch.delenv("FREEFALL_DASHSCOPE_BASE_URL", raising=False)

    # Non-Qwen STT (e.g. OpenAI) must NEVER leak its URL or key into Qwen Live.
    monkeypatch.setenv("DASHSCOPE_API_KEY", "dashscope-only-key")
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "https://api.openai.com/v1")
    monkeypatch.setenv("FREEFALL_STT_API_KEY", "openai-voice-key")
    non_qwen_cfg = Config(stt="openai:gpt-4o-mini-transcribe")
    backend_isolated = make_backend("qwen:qwen3.8-omni-flash-realtime", non_qwen_cfg)
    assert backend_isolated._key == "dashscope-only-key"
    assert (
        backend_isolated.url()
        == "wss://dashscope-intl.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    )


def test_realtime_live_connect_skips_ssl_for_ws_urls(monkeypatch):
    from freefall.live import openai as openai_live_mod

    captured: dict = {}

    class _FakeWS:
        async def send(self, payload: str):
            captured.setdefault("sent", []).append(json.loads(payload))

    class _FakeCM:
        async def __aenter__(self):
            return _FakeWS()

        async def __aexit__(self, exc_type, exc, tb):
            return False

    def _connect(url, **kwargs):
        captured["url"] = url
        captured["kwargs"] = kwargs
        return _FakeCM()

    monkeypatch.setattr(openai_live_mod, "connect", _connect)
    b = QwenOmniBackend("qwen3.8-omni-flash-realtime", api_key=TEST_KEY, base_url="ws://127.0.0.1:8080/api-ws/v1")
    asyncio.run(b.connect("sys", []))
    assert captured["url"] == "ws://127.0.0.1:8080/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    assert captured["kwargs"]["ssl"] is None
    assert captured["kwargs"]["proxy"] is None


def test_realtime_stt_deduplicates_dual_delta_streams_and_handles_done_fallback_and_close_error(monkeypatch):
    from websockets.exceptions import ConnectionClosedError
    from websockets.frames import Close

    monkeypatch.setenv("DASHSCOPE_API_KEY", TEST_KEY)
    monkeypatch.delenv("FREEFALL_STT_BASE_URL", raising=False)
    rec = make_stt("qwen:qwen-audio-3.1-realtime-flash", Config())

    # 1. Server emitting both text and audio_transcript deltas must not duplicate words.
    dual_replies = [
        {"type": "response.text.delta", "delta": "打开"},
        {"type": "response.audio_transcript.delta", "delta": "打开"},
        {"type": "response.text.delta", "delta": "终端"},
        {"type": "response.audio_transcript.delta", "delta": "终端"},
        {"type": "response.done", "response": {"status": "completed"}},
    ]
    monkeypatch.setattr(stt_mod, "ws_connect", _fake_ws_connector(dual_replies, {}))
    assert asyncio.run(rec.transcribe(VOICED, 16000)) == "打开终端"

    # 2. Server returning text only in response.done.response.output still extracts cleanly.
    done_only = [
        {
            "type": "response.done",
            "response": {
                "status": "completed",
                "output": [{"content": [{"type": "output_text", "text": "关闭窗口"}]}],
            },
        }
    ]
    monkeypatch.setattr(stt_mod, "ws_connect", _fake_ws_connector(done_only, {}))
    assert asyncio.run(rec.transcribe(VOICED, 16000)) == "关闭窗口"

    # 3. Abnormal WebSocket close with no text raises a redacted RuntimeError instead of empty string.
    secret = "sk-close-secret-1234567890"

    class _AbortWS:
        async def send(self, payload: str):
            pass

        async def recv(self):
            raise ConnectionClosedError(Close(1008, f"bad token {secret}"), None)

    class _AbortCM:
        async def __aenter__(self):
            return _AbortWS()

        async def __aexit__(self, exc_type, exc, tb):
            return False

    monkeypatch.setattr(stt_mod, "ws_connect", lambda url, **kw: _AbortCM())
    with pytest.raises(RuntimeError, match="closed \\(1008\\)") as exc:
        asyncio.run(rec.transcribe(VOICED, 16000))
    assert secret not in str(exc.value)


def test_qwen_live_strips_chat_completions_and_session_speech_cache_tracks_env(monkeypatch):
    monkeypatch.delenv("FREEFALL_DASHSCOPE_BASE_URL", raising=False)
    monkeypatch.setenv("FREEFALL_STT_API_KEY", TEST_KEY)
    monkeypatch.setenv(
        "FREEFALL_STT_BASE_URL",
        "https://cn-beijing.maas.qianwenaiapi.com/compatible-mode/v1/chat/completions",
    )
    cfg = Config(stt="qwen:qwen3.8-omni-flash-realtime")
    backend = make_backend("qwen:qwen3.8-omni-flash-realtime", cfg)
    assert (
        backend.url() == "wss://cn-beijing.maas.qianwenaiapi.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    )

    # Session.speech() error cache must re-evaluate when FREEFALL_STT_BASE_URL changes.
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "http://remote.invalid/v1")
    s = Session(Config(stt="qwen:qwen3-asr-flash"))
    with pytest.raises(SpeechSetting):
        s.speech()
    assert s.speech_error is not None
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "https://dashscope.aliyuncs.com/compatible-mode/v1")
    assert isinstance(s.speech(), QwenTranscription)

    # voice_check handles invalid stt_language gracefully without raising.
    line, fix = voice_check(Config(stt="qwen:qwen3-asr-flash", stt_language="english123"))
    assert "speech language refused" in line
    assert fix is not None


def test_openai_http_stt_ignores_empty_or_odd_pcm_and_qwen_live_honors_live_overrides(monkeypatch):
    # Empty, odd-length, or non-positive-rate PCM returns "" without issuing an HTTP request.
    def fail_handler(request: httpx.Request) -> httpx.Response:
        raise AssertionError(f"unexpected HTTP call: {request.url}")

    async def run_empty_guards():
        async with _fake_http_client(fail_handler) as c:
            monkeypatch.setattr(stt_mod, "client", lambda _: c)
            rec = OpenAITranscription("gpt-4o-mini-transcribe", TEST_KEY, "https://api.openai.com/v1")
            assert await rec.transcribe(b"", 16000) == ""
            assert await rec.transcribe(b"\x01", 16000) == ""
            assert await rec.transcribe(VOICED, 0) == ""

    asyncio.run(run_empty_guards())

    # Explicit FREEFALL_LIVE_BASE_URL / FREEFALL_LIVE_API_KEY take precedence for Qwen Omni Live.
    monkeypatch.setenv("DASHSCOPE_API_KEY", "dashscope-default-key")
    monkeypatch.setenv("FREEFALL_LIVE_API_KEY", "dedicated-live-key")
    monkeypatch.setenv("FREEFALL_LIVE_BASE_URL", "wss://dashscope.aliyuncs.com/api-ws/v1/realtime")
    backend = make_backend("qwen:qwen3.8-omni-flash-realtime", Config(stt="openai:gpt-4o-mini-transcribe"))
    assert isinstance(backend, QwenOmniBackend)
    assert backend._key == "dedicated-live-key"
    assert backend.url() == "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"


def test_session_media_isolates_audio_during_live_start_and_stop(monkeypatch):
    from freefall.server.session import HEADER

    s = Session(Config(stt="qwen:qwen3-asr-flash"))
    early_calls: list[int] = []
    monkeypatch.setattr(s, "connect_early", lambda payload: early_calls.append(len(payload)))

    audio_frame = HEADER.pack(2, 1.0, 1) + VOICED

    # 1. While Live is connecting (_live_starting), incoming PCM must be dropped cleanly
    #    without populating push-to-talk `self.audio` or triggering `connect_early()`.
    s._live_starting = True
    s.media(audio_frame)
    assert len(s.audio) == 0
    assert not s.audio_overflow
    assert early_calls == []
    s._live_starting = False

    # 2. While `live_stop()` awaits `agent.close()`, trailing PCM chunks must also be dropped
    #    and any pre-existing push-to-talk audio / overflow flag must be cleared.
    async def run_stop_race():
        close_entered = asyncio.Event()
        release_close = asyncio.Event()

        class _SlowAgent:
            backend = SimpleNamespace(name="qwen:qwen3.8-omni-flash-realtime")

            async def close(self):
                close_entered.set()
                await release_close.wait()

        s.audio.extend(VOICED)
        s.audio_overflow = True
        s.live = _SlowAgent()
        stop_task = asyncio.create_task(s.live_stop(notify=False))
        await close_entered.wait()
        assert len(s.audio) == 0
        assert not s.audio_overflow
        # Trailing binary audio arrives while `agent.close()` is still awaiting.
        s.media(audio_frame)
        assert len(s.audio) == 0
        assert early_calls == []
        release_close.set()
        await stop_task
        assert s._live_closing == 0
        assert len(s.audio) == 0
        assert not s.audio_overflow

    asyncio.run(run_stop_race())


def test_custom_realtime_speak_true_parallel_tools_and_openai_error_recovery():
    from freefall.live.openai import CustomRealtimeBackend

    # 1. CustomRealtimeBackend(speak=True) has _turns=None and must keep server_vad create_response=True.
    custom = CustomRealtimeBackend("qwen3-omni", base_url="ws://127.0.0.1:8000/v1/realtime", speak=True)
    upd = custom.session_update("sys", [])
    assert upd["session"]["output_modalities"] == ["audio"]
    assert upd["session"]["audio"]["input"]["turn_detection"]["create_response"] is True
    assert upd["session"]["audio"]["input"]["turn_detection"]["interrupt_response"] is True

    # 2. Parallel tool calls emit exactly one response.create after BOTH finish; dict arguments,
    #    null deltas, and string errors never crash events().
    class _SeqWS:
        def __init__(self, incoming):
            self._in = list(incoming)
            self.sent: list[dict] = []

        async def send(self, payload: str):
            self.sent.append(json.loads(payload))

        async def recv(self):
            if not self._in:
                from websockets.exceptions import ConnectionClosedOK
                from websockets.frames import Close

                raise ConnectionClosedOK(Close(1000, "done"), None)
            return json.dumps(self._in.pop(0))

    async def run_parallel_tools():
        ws = _SeqWS(
            [
                {"type": "response.created"},
                {
                    "type": "response.output_item.done",
                    "item": {"type": "function_call", "call_id": "c1", "name": "act", "arguments": {"x": 1}},
                },
                {
                    "type": "response.output_item.done",
                    "item": {"type": "function_call", "call_id": "c2", "name": "check", "arguments": "{}"},
                },
                {"type": "response.text.delta", "delta": None},
                {"type": "conversation.item.input_audio_transcription.completed", "transcript": None},
                {"type": "error", "error": "transient_string_error"},
                {"type": "response.done", "response": {"status": "completed"}},
            ]
        )
        custom._ws = ws
        evs = [e async for e in custom.events()]
        tool_calls = [e for e in evs if e.kind == "tool_call"]
        assert [(t.call_id, t.args) for t in tool_calls] == [("c1", {"x": 1}), ("c2", {})]
        assert any(e.kind == "error" and "transient_string_error" in e.text for e in evs)
        # No premature response.create before both tools finish.
        await custom.send_tool_result("c1", "act", {"ok": True})
        assert [m["type"] for m in ws.sent if m["type"] == "response.create"] == []
        await custom.send_tool_result("c2", "check", {"ok": True})
        assert [m["type"] for m in ws.sent if m["type"] == "response.create"] == ["response.create"]

    asyncio.run(run_parallel_tools())

    # 3. OpenAIRealtimeBackend(speak=True) releases SpokenTurns.responding on non-freefall_voice_ error.
    async def run_openai_error_recovery():
        oa = OpenAIRealtimeBackend("gpt-realtime-2.1", api_key=TEST_KEY, speak=True)
        ws = _SeqWS([{"type": "error", "error": {"code": "rate_limit_exceeded"}}])
        oa._ws = ws
        oa._turns.begin()
        assert not oa.accepts_mic()
        evs = [e async for e in oa.events()]
        assert any(e.kind == "error" and e.text == "rate_limit_exceeded" for e in evs)
        assert oa.accepts_mic(), "mic must reopen after non-fatal response.create error"

    asyncio.run(run_openai_error_recovery())


def test_egress_live_allowlist_and_stt_disclosure_and_cjk_stop_words(monkeypatch):
    from freefall.audio.utterance import guard_transcript, is_stop
    from freefall.safety import egress

    # 1. Non-owner client cannot bypass remote live_base_url via openai-compatible:<model>.
    cfg = Config(
        live_provider="gemini-live:gemini-4-live",
        live_base_url="wss://remote-omni.example.com/v1/realtime",
        base_urls={"openai-compatible": "http://127.0.0.1:8000/v1"},
    )
    assert not egress.is_local("live provider", "openai-compatible:qwen3-omni", cfg)
    with pytest.raises(ValueError, match="not allowed"):
        egress.check("live provider", "openai-compatible:qwen3-omni", cfg)

    # 2. self_hosted_endpoints reports real STT base URL (including wss://), not default localhost.
    monkeypatch.setenv("FREEFALL_STT_BASE_URL", "wss://remote-stt.example.com/api-ws/v1?api_key=secret")
    cfg_stt = Config(
        stt="openai-compatible:whisper-1",
        base_urls={"openai-compatible": "http://127.0.0.1:8000/v1"},
    )
    eps = egress.self_hosted_endpoints(cfg_stt)
    assert eps["stt"] == "wss://remote-stt.example.com"

    # 3. Repeated unspaced multi-char CJK stop words must trigger stop, never drop as repetition.
    for phrase in (
        "停止停止停止停止停止",
        "取消取消取消取消取消",
        "停下停下停下停下停下",
        "やめてやめてやめてやめてやめて",
    ):
        assert is_stop(phrase)
        text, reason = guard_transcript(phrase)
        assert reason is None
        assert text == phrase

    # 4. resample_pcm16 handles 1-byte / zero-rate safely without IndexError / ZeroDivisionError.
    assert resample_pcm16(b"\x01", 24000, 16000) == b""
    assert resample_pcm16(VOICED, 0, 16000) == b""


def test_live_agent_safety_and_session_early_lifecycle_and_dashscope_urls(monkeypatch):
    from freefall.audio.early import EarlyTranscriber

    # 1. LiveAgent.tool_task("delegate") refuses queuing when session is stopping/paused;
    #    tool_check refuses when frames_held; tool_draw accepts "error" inside quoted label text.
    class _FakeSession:
        def __init__(self):
            self.stopping = True
            self.status = "Paused"
            self.acting = False
            self.job = asyncio.get_running_loop().create_future()
            self.frames_held = "password field focused"
            self.ring = SimpleNamespace(newest=lambda: None)
            self.emitted = []

        def guard_tripped(self):
            return False

        def held_message(self):
            return f"held: {self.frames_held}"

        async def start(self, text, user=False):
            raise ValueError("busy, stop the active task first")

        async def live_act(self, lines):
            return ['label 10 10 "Check error log" (ok)']

    async def run_agent_checks():
        s = _FakeSession()
        backend = SimpleNamespace(name="fake:live", prefers_crops=False, max_fps=1.0)
        agent = LiveAgent(s, backend, SimpleNamespace(), SimpleNamespace(), speak=False)
        res_del = await agent.tool_task("delegate", "open browser")
        assert res_del["ok"] is False
        assert not agent.tasks

        res_chk = await agent.tool_check("is it done?")
        assert res_chk["ok"] is False
        assert "password field focused" in res_chk["error"]

        res_draw = await agent.tool_draw(['label 10 10 "Check error log"'])
        assert res_draw["ok"] is True

    asyncio.run(run_agent_checks())

    # 2. Immediate stop after input.audio.end cancels EarlyTranscriber._task (no orphan).
    async def run_orphan_check():
        started = asyncio.Event()
        cancelled = asyncio.Event()

        class _SlowSTT:
            name = "fake:slow"

            async def transcribe(self, pcm: bytes, rate: int) -> str:
                started.set()
                try:
                    await asyncio.sleep(10)
                except asyncio.CancelledError:
                    cancelled.set()
                    raise
                return "never"

        s = Session(Config(stt="fake:slow"))
        early = EarlyTranscriber(_SlowSTT(), 24000, noise_db=-40.0, heard=True)
        # Verify heard=True preserves calibrated vad.noise_db instead of clobbering on quiet dip.
        early._level(b"\x00\x00" * 480)
        assert early.noise_db > -45.0
        early._start(VOICED)
        await started.wait()
        s.early = early
        s.audio.extend(VOICED)
        await s.receive(json.dumps({"type": "input.audio.end", "data": {}}))
        # Immediately stop before s.transcription has run its first step.
        await s.stop()
        await asyncio.wait_for(cancelled.wait(), timeout=1.0)
        assert cancelled.is_set()

    asyncio.run(run_orphan_check())

    # 3. Qwen Live normalizes base_urls["dashscope"], Config allows wss:// for qwen,
    #    and dashscope: STT honors base_urls["dashscope"].
    monkeypatch.delenv("FREEFALL_LIVE_BASE_URL", raising=False)
    monkeypatch.delenv("FREEFALL_STT_BASE_URL", raising=False)
    monkeypatch.setenv("DASHSCOPE_API_KEY", TEST_KEY)
    cfg = Config(
        base_urls={
            "dashscope": "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "qwen": "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
        }
    )
    assert cfg.base_url("qwen") == "wss://dashscope.aliyuncs.com/api-ws/v1/realtime"
    backend = make_backend("qwen:qwen3.8-omni-flash-realtime", cfg)
    assert backend.url() == "wss://dashscope-intl.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    rec = make_stt("dashscope:qwen3-asr-flash", cfg)
    assert rec.base_url == "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
