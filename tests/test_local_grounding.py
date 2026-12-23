"""Offline tests for local GGUF visual grounding models (download, resume, import, llama-server, graceful fallback)."""

from __future__ import annotations

import hashlib
from pathlib import Path
from types import SimpleNamespace

import httpx
import pytest

from freefall import cli
from freefall.config import Config
from freefall.point import PointerError, get_pointer, grounding_spec
from freefall.point import local_grounding as lg
from freefall.point.grounding import GroundingPointer
from freefall.server.session import Session


def _gguf_bytes(payload: bytes) -> bytes:
    return b"GGUF" + b"\x03\x00\x00\x00" + payload.ljust(24, b"\x00")


def _seed_installed(base: Path, spec: str = "holo3.1:4b") -> tuple[Path, Path]:
    d = lg.model_dir(spec, base)
    d.mkdir(parents=True, exist_ok=True)
    w = d / "Holo-3.1-4B.Q4_K_M.gguf"
    m = d / "Holo-3.1-4B.mmproj-Q8_0.gguf"
    w.write_bytes(_gguf_bytes(b"weights-" + spec.encode()))
    m.write_bytes(_gguf_bytes(b"mmproj-" + spec.encode()))
    lg._write_manifest(spec, w.name, m.name, base_dir=base)
    return w, m


class _FakeProc:
    def __init__(self, *, exit_code: int | None = None) -> None:
        self.returncode = exit_code
        self.terminated = False
        self.killed = False

    def poll(self) -> int | None:
        return self.returncode

    def terminate(self) -> None:
        self.terminated = True
        self.returncode = 0

    def kill(self) -> None:
        self.killed = True
        self.returncode = -9

    def wait(self, timeout: float | None = None) -> int:
        if self.returncode is None:
            self.returncode = 0
        return self.returncode


@pytest.fixture(autouse=True)
def _clean_servers():
    lg.stop_server()
    yield
    lg.stop_server()


def test_canonical_aliases_and_grounding_spec():
    assert lg.canonical_spec("holo") == "holo3.1:4b"
    assert lg.canonical_spec("UI-TARS") == "ui-tars:1.5-7b"
    assert lg.canonical_spec("openskydive") == "openskydive:9b"
    with pytest.raises(lg.LocalGroundingError):
        lg.canonical_spec("unknown:model")

    assert grounding_spec("grounding:local:holo", Config()) == "local:holo3.1:4b"
    assert grounding_spec("grounding:local:ui-tars:1.5-7b", Config()) == "local:ui-tars:1.5-7b"
    with pytest.raises(PointerError):
        grounding_spec("", Config())


def test_install_official_to_china_mirror_fallback_and_sha256(tmp_path: Path):
    weight_data = _gguf_bytes(b"holo-weights-v1" * 16)
    mmproj_data = _gguf_bytes(b"holo-mmproj-v1" * 8)
    weight_sha = hashlib.sha256(weight_data).hexdigest()
    mmproj_sha = hashlib.sha256(mmproj_data).hexdigest()
    seen_hosts: list[str] = []

    def handler(req: httpx.Request) -> httpx.Response:
        seen_hosts.append(req.url.host)
        if req.url.path.startswith("/api/models/"):
            if req.url.host == "huggingface.co":
                return httpx.Response(503)
            return httpx.Response(
                200,
                json={
                    "siblings": [
                        {
                            "rfilename": "Holo-3.1-4B.Q4_K_M.gguf",
                            "lfs": {"oid": weight_sha, "size": len(weight_data)},
                        },
                        {
                            "rfilename": "Holo-3.1-4B.mmproj-Q8_0.gguf",
                            "lfs": {"oid": mmproj_sha, "size": len(mmproj_data)},
                        },
                    ]
                },
            )
        if req.url.host == "huggingface.co":
            return httpx.Response(502)
        if req.url.path.endswith("Holo-3.1-4B.mmproj-Q8_0.gguf"):
            return httpx.Response(200, content=mmproj_data, headers={"Content-Length": str(len(mmproj_data))})
        if req.url.path.endswith("Holo-3.1-4B.Q4_K_M.gguf"):
            return httpx.Response(200, content=weight_data, headers={"Content-Length": str(len(weight_data))})
        return httpx.Response(404)

    progress_vals: list[float] = []
    w, m = lg.install(
        "holo3.1:4b",
        progress=progress_vals.append,
        base_dir=tmp_path,
        transport=httpx.MockTransport(handler),
    )
    assert "huggingface.co" in seen_hosts
    assert "hf-mirror.com" in seen_hosts
    assert w.read_bytes() == weight_data
    assert m.read_bytes() == mmproj_data
    assert progress_vals[-1] == 1.0
    assert lg.installed("holo3.1:4b", tmp_path)
    assert lg.partial_progress("holo3.1:4b", tmp_path) == 0.0


def test_install_resumes_from_partial_range_and_discards_corrupt_prefix(tmp_path: Path):
    weight_data = _gguf_bytes(b"0123456789ABCDEF" * 32)
    mmproj_data = _gguf_bytes(b"MMPROJ_DATA" * 16)
    weight_sha = hashlib.sha256(weight_data).hexdigest()
    mmproj_sha = hashlib.sha256(mmproj_data).hexdigest()

    d = lg.model_dir("ui-tars:1.5-7b", tmp_path)
    d.mkdir(parents=True, exist_ok=True)
    # Seed a valid partial `.resume` for weights AND a corrupt HTML `.resume` for mmproj.
    split = 64
    (d / "UI-TARS-1.5-7B.Q4_K_M.gguf.resume").write_bytes(weight_data[:split])
    (d / "mmproj-Q8_0.gguf.resume").write_bytes(b"<html>502 Bad Gateway</html>")
    assert lg.partial_progress("ui-tars:1.5-7b", tmp_path) > 0.0

    seen_ranges: dict[str, str | None] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        if req.url.path.startswith("/api/models/"):
            return httpx.Response(
                200,
                json={
                    "siblings": [
                        {
                            "rfilename": "UI-TARS-1.5-7B.Q4_K_M.gguf",
                            "lfs": {"oid": weight_sha, "size": len(weight_data)},
                        },
                        {"rfilename": "mmproj-Q8_0.gguf", "lfs": {"oid": mmproj_sha, "size": len(mmproj_data)}},
                    ]
                },
            )
        rng = req.headers.get("Range")
        if req.url.path.endswith("mmproj-Q8_0.gguf"):
            seen_ranges["mmproj"] = rng
            return httpx.Response(200, content=mmproj_data, headers={"Content-Length": str(len(mmproj_data))})
        if req.url.path.endswith("UI-TARS-1.5-7B.Q4_K_M.gguf"):
            seen_ranges["weight"] = rng
            assert rng == f"bytes={split}-"
            tail = weight_data[split:]
            return httpx.Response(
                206,
                content=tail,
                headers={"Content-Range": f"bytes {split}-{len(weight_data) - 1}/{len(weight_data)}"},
            )
        return httpx.Response(404)

    w, m = lg.install("ui-tars:1.5-7b", base_dir=tmp_path, transport=httpx.MockTransport(handler))
    assert seen_ranges["mmproj"] is None  # Corrupt HTML prefix was wiped before requesting.
    assert seen_ranges["weight"] == f"bytes={split}-"
    assert w.read_bytes() == weight_data
    assert m.read_bytes() == mmproj_data


def test_install_rejects_sha256_mismatch(tmp_path: Path):
    good = _gguf_bytes(b"real-bytes")
    bad = _gguf_bytes(b"tampered!!")
    expected_sha = hashlib.sha256(good).hexdigest()

    def handler(req: httpx.Request) -> httpx.Response:
        if req.url.path.startswith("/api/models/"):
            return httpx.Response(
                200,
                json={
                    "siblings": [
                        {"rfilename": "Holo-3.1-4B.Q4_K_M.gguf", "lfs": {"oid": expected_sha, "size": len(good)}},
                        {"rfilename": "Holo-3.1-4B.mmproj-Q8_0.gguf", "lfs": {"oid": expected_sha, "size": len(good)}},
                    ]
                },
            )
        return httpx.Response(200, content=bad, headers={"Content-Length": str(len(bad))})

    with pytest.raises(lg.LocalGroundingError, match="SHA-256 mismatch"):
        lg.install(
            "holo3.1:4b",
            base_dir=tmp_path,
            transport=httpx.MockTransport(handler),
            hosts=("https://huggingface.co",),
        )
    assert not lg.installed("holo3.1:4b", tmp_path)


def test_import_and_remove_local_folder(tmp_path: Path):
    src = tmp_path / "downloads"
    src.mkdir()
    (src / "OpenSkydive-9B-preview.Q4_K_M.gguf").write_bytes(_gguf_bytes(b"os-9b-weights" * 8))
    (src / "OpenSkydive-9B-preview.mmproj-Q8_0.gguf").write_bytes(_gguf_bytes(b"os-9b-mmproj" * 4))
    store = tmp_path / "store"

    w, m = lg.import_model("openskydive:9b", src, base_dir=store)
    assert w.is_file() and m.is_file()
    assert lg.installed("openskydive:9b", store)

    lg.remove("openskydive", base_dir=store)
    assert not lg.installed("openskydive:9b", store)


def test_import_rejects_folder_without_valid_gguf_pair(tmp_path: Path):
    src = tmp_path / "bad"
    src.mkdir()
    (src / "not-gguf.gguf").write_bytes(b"NOT_A_GGUF_FILE_AT_ALL")
    with pytest.raises(lg.LocalGroundingError, match="GGUF header"):
        lg.import_model("holo3.1:4b", src, base_dir=tmp_path / "store")


def test_ensure_server_running_loopback_reuse_vram_swap_and_early_crash(tmp_path: Path):
    _seed_installed(tmp_path, "holo3.1:4b")
    _seed_installed(tmp_path, "ui-tars:1.5-7b")
    spawned: list[tuple[list[str], _FakeProc]] = []

    def fake_spawn(cmd: list[str], **_kw):
        p = _FakeProc()
        spawned.append((cmd, p))
        return p

    url1 = lg.ensure_server_running(
        "holo3.1:4b",
        base_dir=tmp_path,
        port=18081,
        spawn=fake_spawn,
        health_check=lambda u: u == "http://127.0.0.1:18081/health",
    )
    assert url1 == "http://127.0.0.1:18081/v1"
    assert len(spawned) == 1
    cmd0 = spawned[0][0]
    assert "--host" in cmd0 and cmd0[cmd0.index("--host") + 1] == "127.0.0.1"
    assert "--no-webui" in cmd0 and "--mmproj" in cmd0

    # Reusing the same model does NOT spawn a second server.
    url1_again = lg.ensure_server_running(
        "holo", base_dir=tmp_path, port=18082, spawn=fake_spawn, health_check=lambda _: True
    )
    assert url1_again == url1
    assert len(spawned) == 1

    # Switching to another grounding model terminates the previous server to free GPU VRAM.
    url2 = lg.ensure_server_running(
        "ui-tars:1.5-7b", base_dir=tmp_path, port=18083, spawn=fake_spawn, health_check=lambda _: True
    )
    assert url2 == "http://127.0.0.1:18083/v1"
    assert spawned[0][1].terminated is True
    assert len(spawned) == 2

    # Alias stop terminates the active server cleanly.
    lg.stop_server("ui-tars")
    assert spawned[1][1].terminated is True

    # Early exit surfaces a clear error with exit code.
    with pytest.raises(lg.LocalGroundingError, match="exited early"):
        lg.ensure_server_running(
            "holo3.1:4b",
            base_dir=tmp_path,
            port=18084,
            spawn=lambda _cmd, **_kw: _FakeProc(exit_code=137),
            health_check=lambda _: False,
        )


def test_get_pointer_and_session_graceful_fallback_when_unconfigured_or_missing(tmp_path: Path, monkeypatch):
    monkeypatch.setenv("FREEFALL_GROUNDING_MODELS_DIR", str(tmp_path))
    monkeypatch.setattr(lg, "find_llama_server", lambda: None)

    # 1. Default (unconfigured): pointer is None, zero work done.
    s_off = Session(Config(pointer=""))
    assert s_off.pointer() is None

    # 2. Configured local grounding model, but weights NOT installed yet:
    #    get_pointer raises PointerError, and Session.pointer() gracefully falls back to None.
    with pytest.raises(PointerError, match="not downloaded yet"):
        get_pointer("grounding:local:holo3.1:4b", Config())
    s_missing = Session(Config(pointer="grounding:local:holo3.1:4b"))
    assert s_missing.pointer() is None

    # 3. Weights installed, but llama-server runtime missing -> still gracefully falls back to None.
    _seed_installed(tmp_path, "holo3.1:4b")
    with pytest.raises(PointerError, match="llama-server runtime"):
        get_pointer("grounding:local:holo3.1:4b", Config())
    s_no_rt = Session(Config(pointer="grounding:local:holo3.1:4b"))
    assert s_no_rt.pointer() is None

    # 4. Both weights and llama-server present -> returns GroundingPointer backed by LocalGroundingProvider.
    fake_exe = tmp_path / "llama-server"
    fake_exe.write_bytes(b"")
    monkeypatch.setattr(lg, "find_llama_server", lambda: fake_exe)
    ptr = get_pointer("grounding:local:holo3.1:4b", Config())
    assert isinstance(ptr, GroundingPointer)
    assert isinstance(ptr.provider, lg.LocalGroundingProvider)
    assert ptr.provider.spec == "holo3.1:4b"


def test_cli_grounding_model_status_remove_and_doctor_check(tmp_path: Path, monkeypatch, capsys):
    monkeypatch.setenv("FREEFALL_GROUNDING_MODELS_DIR", str(tmp_path))
    monkeypatch.setattr(lg, "find_llama_server", lambda: None)

    rc = cli.cmd_grounding_model(SimpleNamespace(action="status", model=None, source=None))
    assert rc == 0
    out = capsys.readouterr().out
    assert "holo3.1:4b missing" in out
    assert "ui-tars:1.5-7b missing" in out
    assert "openskydive:9b missing" in out
    assert "llama-runtime missing" in out

    # Doctor pointer_check reports clear status for unconfigured / missing / needs runtime / ready.
    off_check = cli.pointer_check(Config(pointer=""))
    assert off_check[0].startswith("off ")
    assert off_check[1] is None
    assert cli.pointer_check(Config(pointer="grounding:local:holo3.1:4b"))[0].startswith("NOT INSTALLED")

    _seed_installed(tmp_path, "holo3.1:4b")
    assert cli.pointer_check(Config(pointer="grounding:local:holo3.1:4b"))[0].startswith("NEEDS RUNTIME")

    fake_exe = tmp_path / "llama-server"
    fake_exe.write_bytes(b"")
    monkeypatch.setattr(lg, "find_llama_server", lambda: fake_exe)
    assert cli.pointer_check(Config(pointer="grounding:local:holo3.1:4b"))[0].startswith("grounding ok")

    rc = cli.cmd_grounding_model(SimpleNamespace(action="status", model=None, source=None))
    assert rc == 0
    out2 = capsys.readouterr().out
    assert "holo3.1:4b ready" in out2
    assert "llama-runtime ready" in out2

    rc = cli.cmd_grounding_model(SimpleNamespace(action="remove", model="holo3.1:4b", source=None))
    assert rc == 0
    assert not lg.installed("holo3.1:4b", tmp_path)
