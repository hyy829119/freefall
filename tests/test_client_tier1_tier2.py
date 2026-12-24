"""Offline tests for Tier 1 + Tier 2 client/server hardening:
- UIPI elevated-window error handling in SessionBrain dispatch
- Offline wake-word standby gate in Session.listen
- Packaging SHA256 generator/verifier and Scoop/WinGet manifest renderer
"""

from __future__ import annotations

import asyncio
import importlib.util
import json
from pathlib import Path
from types import SimpleNamespace

from freefall.commands import parse_line
from freefall.server.dispatch import SessionBrain
from freefall.server.session import Session, classify_wake_transcript


def _load_verify_release():
    path = Path(__file__).resolve().parents[1] / "scripts" / "packaging" / "verify_release.py"
    spec = importlib.util.spec_from_file_location("verify_release", path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_classify_wake_transcript_cn_en_and_stop():
    assert classify_wake_transcript("你好 Freefall，打开记事本") == ("wake", "打开记事本")
    assert classify_wake_transcript("Hey freefour! Open Chrome") == ("wake", "Open Chrome")
    assert classify_wake_transcript("你好小飞") == ("wake", None)
    assert classify_wake_transcript("停止 Freefall") == ("stop", None)
    assert classify_wake_transcript("stop freefall") == ("stop", None)
    assert classify_wake_transcript("办公室里大家随便聊聊天气") == ("ignore", None)
    assert classify_wake_transcript("嗨搭档，保存文档", custom_phrases="嗨搭档") == ("wake", "保存文档")


def test_session_listen_wake_word_gate_offline(monkeypatch):
    monkeypatch.setenv("FREEFALL_WAKE_WORD", "1")
    monkeypatch.setenv("FREEFALL_WAKE_PHRASE", "嗨助手")

    emitted: list[tuple[str, dict]] = []
    started: list[str] = []
    stopped: list[bool] = []
    transcripts = iter(
        [
            "大家下午好，随便聊聊",
            "你好 Freefall",
            "打开计算器",
            "嗨助手，新建标签页",
            "停止 Freefall",
        ]
    )

    class _FakeSpeech:
        async def transcribe(self, pcm: bytes, rate: int) -> str:
            return next(transcripts)

    cfg = SimpleNamespace(ring_size=4, data_dir=None)
    s = Session(cfg, ws=None)

    async def fake_emit(kind, **data):
        emitted.append((kind, data))

    async def fake_start(text, user=False):
        started.append(text)

    async def fake_stop():
        stopped.append(True)

    s.emit = fake_emit
    s.start = fake_start
    s.stop = fake_stop
    s.speech = lambda: _FakeSpeech()
    s.guard_tripped = lambda: False

    # Non-silent synthetic PCM (24 kHz, 0.3 s tone well above silence threshold)
    loud_pcm = b"\x00\x28" * 3600

    async def run_all():
        # 1. Ambient speech ignored cleanly -> zero task started, zero error spam,
        #    and emits wake_standby label so clients clear transcribing and re-arm Local Live.
        await s.listen(loud_pcm)
        assert started == []
        assert not any(k == "error" for k, _ in emitted)
        assert ("computer.label.updated", {"label": "Listening", "detail": "wake_standby"}) in emitted

        # 2. Bare wake phrase arms 15 s window, replies via `say`, and emits wake_armed.
        emitted.clear()
        await s.listen(loud_pcm)
        assert started == []
        assert any(k == "say" for k, _ in emitted)
        assert ("computer.label.updated", {"label": "Listening", "detail": "wake_armed"}) in emitted

        # 3. Follow-up utterance inside armed window executes immediately and disarms.
        await s.listen(loud_pcm)
        assert started == ["打开计算器"]

        # 4. Single-breath custom wake phrase + command strips prefix and runs immediately.
        await s.listen(loud_pcm)
        assert started == ["打开计算器", "新建标签页"]

        # 5. Stop wake phrase invokes stop().
        await s.listen(loud_pcm)
        assert stopped == [True]

    asyncio.run(run_all())


def test_dispatch_uipi_error_emits_say_and_stops_without_retries():
    emitted: list[tuple[str, dict]] = []
    triggers: list[str] = []

    class _FakeSession:
        def __init__(self):
            self.local = True
            self.serial = 0
            self.cmd_id = None
            self.sent_cmd_id = None
            self.platform = "windows"
            self.capabilities = set()
            self.state = {}

        async def emit(self, kind, **data):
            emitted.append((kind, data))

    fake_s = _FakeSession()
    brain = SessionBrain.__new__(SessionBrain)
    brain.executor = SimpleNamespace(s=fake_s, effective_mode="drive")
    brain.interrupted = asyncio.Event()
    brain.killswitch = SimpleNamespace(stopped=False, trigger=lambda why: triggers.append(why))
    brain._releasing = False
    brain._recoveries = 0
    brain._done_summary = "stale"
    brain._refused_turn = False
    brain.feedback = []
    brain.refuses = lambda _cmd: False
    brain.refuses_draw = lambda *_a: False
    brain.skips_past_stroke_limit = lambda *_a: False

    async def fake_report(_t):
        return None

    brain.report = fake_report
    brain.interrupt = lambda _why: brain.interrupted.set()

    # Patch Brain._dispatch to record a client UIPI refusal.
    from freefall.brain.loop import Brain

    orig_dispatch = Brain._dispatch

    async def fake_super_dispatch(self, cmd, timing, frame, assessment=None, plan=None):
        timing.extra["error"] = (
            "uipi: Taskmgr.exe runs as administrator and blocks input from standard Freefall; "
            "act on it yourself or restart Freefall as administrator"
        )

    Brain._dispatch = fake_super_dispatch
    try:
        cmd = parse_line("click 100 100", width=1920, height=1080)
        timing = SimpleNamespace(extra={})
        frame = SimpleNamespace(seq=1, meta={"display": 1})
        asyncio.run(brain._dispatch(cmd, timing, frame))
    finally:
        Brain._dispatch = orig_dispatch

    assert brain._recoveries == 0
    assert any(k == "say" and "Taskmgr.exe" in d.get("text", "") for k, d in emitted)
    assert len(triggers) == 1 and "uipi:" in triggers[0]


def test_verify_release_checksums_and_manifests_offline(tmp_path):
    mod = _load_verify_release()
    zip_path = tmp_path / "freefall-windows-x86_64.zip"
    zip_path.write_bytes(b"PK\x03\x04freefall-synthetic-release-bytes")
    sums = tmp_path / "SHA256SUMS.txt"
    digests = mod.write_checksums([zip_path], sums)
    assert zip_path.name in digests
    assert mod.verify_checksums(sums, tmp_path) == []

    # Render Scoop + WinGet manifests and verify SHA256 matches.
    out_dir = tmp_path / "manifests"
    rc = mod.main(
        [
            "manifests",
            "--version",
            "0.4.1",
            "--url",
            "https://example.invalid/freefall-windows-x86_64.zip",
            "--zip",
            str(zip_path),
            "--out-dir",
            str(out_dir),
        ]
    )
    assert rc == 0
    scoop = json.loads((out_dir / "freefall.json").read_text(encoding="utf-8"))
    assert scoop["version"] == "0.4.1"
    assert scoop["architecture"]["64bit"]["hash"] == digests[zip_path.name]
    winget = (out_dir / "Freefall.yaml").read_text(encoding="utf-8")
    assert f"InstallerSha256: {digests[zip_path.name].upper()}" in winget

    # Tampering fails verification cleanly.
    zip_path.write_bytes(b"tampered")
    errs = mod.verify_checksums(sums, tmp_path)
    assert len(errs) == 1 and "sha256 mismatch" in errs[0]
