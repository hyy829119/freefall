"""Offline tests for Batch 2: local speech language fallback (#3645), disk-space
pre-check (#3472), model refresh after repair/removal (#3475), Windows doctor
PortAudio timeout (#2882), and LM Studio / vLLM model verification (#3471)."""

from __future__ import annotations

import asyncio
import builtins
import os
import threading
from types import SimpleNamespace
from unittest.mock import Mock

import httpx
import pytest

from freefall import cli
from freefall.audio import local_speech
from freefall.config import Config


# ----------------------------------------------------------- #3645 language fallback
@pytest.mark.parametrize(
    ("hint", "expected"),
    [
        ("zh-CN", "whisper:small"),
        ("ja_JP", "whisper:small"),
        ("fr-CA", "canary:180m-flash"),
        ("yue", "whisper:turbo"),
        ("auto", "canary:180m-flash"),
        ("zz", "canary:180m-flash"),
    ],
)
def test_downloaded_prefers_language_matching_local_model(monkeypatch, tmp_path, hint: str, expected: str):
    monkeypatch.setenv("FREEFALL_MODELS_DIR", str(tmp_path))
    ready = {"canary:180m-flash", "whisper:small", "whisper:turbo"}
    monkeypatch.setattr(local_speech, "problem", lambda spec: None if spec in ready else "missing")
    for spec, tokens in [
        ("whisper:small", '{"<|zh|>":1,"<|ja|>":2,"<|fr|>":3}'),
        ("whisper:turbo", '{"<|zh|>":1,"<|ja|>":2,"<|yue|>":3}'),
    ]:
        folder = local_speech.model_dir(spec)
        folder.mkdir(parents=True)
        (folder / "added_tokens.json").write_text(tokens, encoding="utf-8")

    assert local_speech.downloaded(language_hint=hint) == expected


def test_downloaded_handles_parakeet_qwen_and_missing_token_files(monkeypatch, tmp_path):
    monkeypatch.setenv("FREEFALL_MODELS_DIR", str(tmp_path))
    ready = {"parakeet:v3", "whisper:small", "qwen3-asr:0.6b"}
    monkeypatch.setattr(local_speech, "problem", lambda spec: None if spec in ready else "missing")
    folder = local_speech.model_dir("whisper:small")
    folder.mkdir(parents=True)
    (folder / "added_tokens.json").write_text('{"<|zh|>":1,"<|de|>":2}', encoding="utf-8")

    assert local_speech.downloaded(language_hint="de") == "parakeet:v3"
    assert local_speech.downloaded(language_hint="zh") == "whisper:small"
    assert local_speech.downloaded(exclude="whisper:small", language_hint="zh") == "qwen3-asr:0.6b"
    assert local_speech.downloaded(language_hint="invalid-hint") == "parakeet:v3"


# ----------------------------------------------------------- #3472 disk-space check
def test_install_rejects_insufficient_disk_space_before_download(monkeypatch, tmp_path):
    monkeypatch.setenv("FREEFALL_MODELS_DIR", str(tmp_path))
    spec = "parakeet:v3"
    tiny_model = local_speech.LocalModel(
        "tiny-test",
        "owner/repo",
        "deadbeef",
        {"a.onnx": ("a.onnx", 5000, "0" * 64), "vocab.txt": ("vocab.txt", 10, "1" * 64)},
        "nemo-conformer-tdt",
        "int8",
    )
    monkeypatch.setitem(local_speech.MODELS, spec, tiny_model)
    monkeypatch.setattr("shutil.disk_usage", lambda _: Mock(free=3000))

    seen: list[str] = []

    def handler(req: httpx.Request) -> httpx.Response:
        seen.append(str(req.url))
        return httpx.Response(200, content=b"")

    with httpx.Client(transport=httpx.MockTransport(handler)) as client:
        with pytest.raises(local_speech.LocalSpeechError) as exc:
            local_speech.install(spec, http=client)

    msg = str(exc.value)
    assert "5010" in msg and "3000" in msg and "2010" in msg
    assert seen == []


# ----------------------------------------------------------- #3475 hot refresh on repair/removal
def test_warm_speech_model_reloads_after_repair_and_discards_mid_request_replacement(monkeypatch, tmp_path):
    monkeypatch.setenv("FREEFALL_MODELS_DIR", str(tmp_path))
    spec = "parakeet:v3"
    tiny_model = local_speech.LocalModel(
        "tiny-refresh",
        "owner/repo",
        "deadbeef",
        {"vocab.txt": ("vocab.txt", 10, "1" * 64)},
        "nemo-conformer-tdt",
        "int8",
    )
    monkeypatch.setitem(local_speech.MODELS, spec, tiny_model)
    monkeypatch.setattr(local_speech, "python_supported", lambda: True)
    monkeypatch.setattr(local_speech, "runtime_available", lambda: True)
    monkeypatch.setattr(local_speech, "_model", None)
    monkeypatch.setattr(local_speech, "_loaded_files", None)

    folder = local_speech.model_dir(spec)
    folder.mkdir(parents=True)
    vocab = folder / "vocab.txt"
    vocab.write_bytes(b"edit title")

    loads: list[str] = []
    closed: list[str] = []

    class FakeModel:
        def __init__(self, s: str):
            self.spec = s
            self.word = (local_speech.model_dir(s) / "vocab.txt").read_text(encoding="utf-8")
            loads.append(self.word)

        def transcribe(self, *args):
            return self.word

        def close(self):
            closed.append(self.word)

    monkeypatch.setattr(local_speech, "Model", FakeModel)

    assert local_speech._run(spec, b"audio") == "edit title"
    assert loads == ["edit title"]

    # Atomically replace file with same size and even same mtime -> inode changes, must reload.
    rep = vocab.with_suffix(".new")
    rep.write_bytes(b"read title")
    stamp = vocab.stat().st_mtime_ns
    os.utime(rep, ns=(stamp, stamp))
    rep.replace(vocab)

    assert local_speech._run(spec, b"audio") == "read title"
    assert loads == ["edit title", "read title"]
    assert closed == ["edit title"]

    # Remove file -> fails immediately instead of returning stale cached word.
    vocab.unlink()
    with pytest.raises(local_speech.LocalSpeechError, match="not downloaded"):
        local_speech._run(spec, b"audio")
    assert closed == ["edit title", "read title"]


# ----------------------------------------------------------- #2882 Windows doctor PortAudio timeout
def test_windows_doctor_mic_timeout_includes_portaudio_import(monkeypatch):
    release = threading.Event()
    check = Mock()
    real_import = builtins.__import__
    worker = None

    def slow_import(name, *args, **kwargs):
        nonlocal worker
        if name != "sounddevice":
            return real_import(name, *args, **kwargs)
        worker = threading.current_thread()
        release.wait(2)
        return SimpleNamespace(check_input_settings=check)

    monkeypatch.setattr(builtins, "__import__", slow_import)
    monkeypatch.setattr(cli, "_MIC_QUERY_TIMEOUT_S", 0.05)
    try:
        rows = cli._perm_checks_windows()
        assert rows[-1][:2] == ("Microphone", "unverified")
        check.assert_not_called()
    finally:
        release.set()
        if worker is not None and worker is not threading.current_thread():
            worker.join(2)
    assert worker is not None and not worker.is_alive()


# ----------------------------------------------------------- #3471 doctor checks selected LM Studio/vLLM model
@pytest.mark.parametrize("vendor", ["lmstudio", "vllm"])
@pytest.mark.parametrize(
    ("model", "listed", "expect_missing"),
    [
        ("vision:4b", "vision:8b", True),
        ("vision:4b", "vision:4b", False),
        ("Team/Model", "team/model", True),
    ],
)
def test_local_servers_checks_exact_selected_model_for_lmstudio_and_vllm(
    monkeypatch, vendor: str, model: str, listed: str, expect_missing: bool
):
    for v in ("ollama", "lmstudio", "vllm"):
        monkeypatch.delenv(f"FREEFALL_{v.upper()}_BASE_URL", raising=False)

    ports = {"ollama": 11434, "lmstudio": 1234, "vllm": 8000}

    def handler(request: httpx.Request) -> httpx.Response:
        name = listed if request.url.port == ports[vendor] else model
        return httpx.Response(200, json={"data": [None, {"id": " "}, {"id": name}]})

    cfg = Config(provider=f"{vendor}:{model}", decider="local")
    statuses = dict(asyncio.run(cli._local_servers(cfg, transport=httpx.MockTransport(handler))))
    assert statuses[vendor].endswith(cli.MODEL_NOT_LISTED) is expect_missing
