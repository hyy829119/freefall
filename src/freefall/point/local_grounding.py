"""On-device GUI visual grounding models (GGUF + mmproj) run locally via llama-server.

Optional enhancement (OFF by default): when unconfigured, nothing is downloaded,
no local server is started, and zero GPU VRAM is used. When the user downloads
and enables one of the catalog models (`holo3.1:4b`, `ui-tars:1.5-7b`,
`openskydive:9b`), the local brain lazily starts a loopback-only `llama-server`
(`127.0.0.1`) serving that GGUF + multimodal projector (`mmproj`) and routes
`point "..."` instructions through `GroundingPointer`.

Downloads try official Hugging Face first and fall back automatically to the
China mirror (`hf-mirror.com`), with HTTP Range `.resume` support, GGUF header
checks, and SHA-256 verification whenever the Hub reports an LFS hash.
"""

from __future__ import annotations

import atexit
import errno
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx

from ..commands import NORM1000
from ..config import Config
from ..providers.base import Frame, Message, ProviderError, StreamTiming, ToolSpec
from ..providers.openai_compatible import OpenAICompatibleProvider

HF_OFFICIAL = "https://huggingface.co"
HF_MIRROR_CN = "https://hf-mirror.com"
GGUF_MAGIC = b"GGUF"
CHUNK = 1 << 20
_FLUSH_BYTES = 256 << 10
_FLUSH_INTERVAL_S = 5.0
_RESUME_SUFFIX = ".resume"
_CONTENT_RANGE_RE = re.compile(r"^bytes\s+(\d+)-(\d+)/(\d+|\*)$", re.IGNORECASE)
_UNSATISFIABLE_RANGE_RE = re.compile(r"^bytes\s+\*/(\d+)$", re.IGNORECASE)
MAX_RESUME_CONTINUATIONS = 16


class LocalGroundingError(RuntimeError):
    """Actionable error for local grounding model download, import, or server launch."""


@dataclass(frozen=True)
class GroundingModelSpec:
    id: str
    name: str
    repo: str
    model_candidates: tuple[str, ...]
    mmproj_candidates: tuple[str, ...]
    approx_bytes: int
    recommended_vram_gb: int
    coordinate_space: str = NORM1000
    description: str = ""


DEFAULT = "holo3.1:4b"

MODELS: dict[str, GroundingModelSpec] = {
    "holo3.1:4b": GroundingModelSpec(
        id="holo3.1:4b",
        name="Holo-3.1 4B (Q4_K_M)",
        repo="mradermacher/Holo-3.1-4B-GGUF",
        model_candidates=("Holo-3.1-4B.Q4_K_M.gguf",),
        mmproj_candidates=("Holo-3.1-4B.mmproj-Q8_0.gguf", "Holo-3.1-4B.mmproj-f16.gguf", "mmproj-Q8_0.gguf"),
        approx_bytes=3_700_000_000,
        recommended_vram_gb=4,
        description="Compact 4B GUI grounder (~3.7 GB). Fits 8 GB GPUs alongside local Qwen3-ASR.",
    ),
    "ui-tars:1.5-7b": GroundingModelSpec(
        id="ui-tars:1.5-7b",
        name="UI-TARS-1.5 7B (Q4_K_M)",
        repo="mradermacher/UI-TARS-1.5-7B-GGUF",
        model_candidates=("UI-TARS-1.5-7B.Q4_K_M.gguf",),
        mmproj_candidates=("mmproj-Q8_0.gguf", "UI-TARS-1.5-7B.mmproj-Q8_0.gguf", "mmproj-f16.gguf"),
        approx_bytes=5_700_000_000,
        recommended_vram_gb=6,
        description="High-accuracy 7B desktop GUI grounding model (~5.7 GB, ~6.5 GB VRAM).",
    ),
    "openskydive:9b": GroundingModelSpec(
        id="openskydive:9b",
        name="OpenSkydive 9B (Q4_K_M)",
        repo="mradermacher/OpenSkydive-9B-preview-GGUF",
        model_candidates=("OpenSkydive-9B-preview.Q4_K_M.gguf",),
        mmproj_candidates=(
            "OpenSkydive-9B-preview.mmproj-Q8_0.gguf",
            "mmproj-Q8_0.gguf",
            "OpenSkydive-9B-preview.mmproj-f16.gguf",
            "mmproj-f16.gguf",
        ),
        approx_bytes=6_800_000_000,
        recommended_vram_gb=8,
        description="9B open desktop motor/grounding model (~6.8 GB; best on 8–12 GB+ GPUs).",
    ),
}

ALIASES: dict[str, str] = {
    "holo": "holo3.1:4b",
    "holo3.1": "holo3.1:4b",
    "holo-3.1": "holo3.1:4b",
    "ui-tars": "ui-tars:1.5-7b",
    "uitars": "ui-tars:1.5-7b",
    "openskydive": "openskydive:9b",
}


def canonical_spec(spec: str) -> str:
    low = (spec or "").strip().lower()
    if low in MODELS:
        return low
    if low in ALIASES:
        return ALIASES[low]
    raise LocalGroundingError(f"unknown local grounding model {spec!r} (choose one of: {', '.join(MODELS)})")


def is_local_grounding_spec(spec: str) -> bool:
    low = (spec or "").strip().lower()
    return low in MODELS or low in ALIASES


def models_root(base_dir: Path | None = None) -> Path:
    if base_dir is not None:
        return Path(base_dir)
    env = os.environ.get("FREEFALL_GROUNDING_MODELS_DIR", "").strip()
    if env:
        return Path(env).expanduser()
    return Path.home() / ".freefall" / "grounding-models"


def model_dir(spec: str, base_dir: Path | None = None) -> Path:
    canon = canonical_spec(spec)
    slug = canon.replace(":", "-").replace("/", "-")
    return models_root(base_dir) / slug


def _manifest_path(spec: str, base_dir: Path | None = None) -> Path:
    return model_dir(spec, base_dir) / "model.json"


def _is_valid_gguf(path: Path) -> bool:
    try:
        if not path.is_file() or path.stat().st_size < 16:
            return False
        with path.open("rb") as f:
            return f.read(4) == GGUF_MAGIC
    except OSError:
        return False


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(CHUNK):
            h.update(chunk)
    return h.hexdigest()


def installed_paths(spec: str, base_dir: Path | None = None) -> tuple[Path, Path] | None:
    """Return `(model_gguf, mmproj_gguf)` when `spec` is installed and valid, else `None`."""
    d = model_dir(spec, base_dir)
    mp = _manifest_path(spec, base_dir)
    if mp.is_file():
        try:
            meta = json.loads(mp.read_text(encoding="utf-8"))
            m_path = d / str(meta.get("model_file") or "")
            p_path = d / str(meta.get("mmproj_file") or "")
            if _is_valid_gguf(m_path) and _is_valid_gguf(p_path):
                return (m_path, p_path)
        except (OSError, ValueError):
            pass
    # Also detect manually placed GGUF pairs in the folder without a manifest.
    if d.is_dir():
        found = _discover_gguf_pair(d)
        if found is not None:
            return found
    return None


def installed(spec: str, base_dir: Path | None = None) -> bool:
    return installed_paths(spec, base_dir) is not None


def partial_progress(spec: str, base_dir: Path | None = None) -> float:
    """Fraction of resumable download progress on disk `(0.0..0.99)`, or `0.0`."""
    canon = canonical_spec(spec)
    entry = MODELS[canon]
    d = model_dir(canon, base_dir)
    if not d.is_dir() or installed(canon, base_dir):
        return 0.0
    total = 0
    for p in d.iterdir():
        if p.is_file() and (p.name.endswith(_RESUME_SUFFIX) or p.name.endswith(".gguf")):
            try:
                total += p.stat().st_size
            except OSError:
                pass
    if total <= 0:
        return 0.0
    return min(0.99, max(0.01, total / max(1, entry.approx_bytes)))


def _discover_gguf_pair(folder: Path) -> tuple[Path, Path] | None:
    ggufs = sorted(
        (p for p in folder.iterdir() if p.is_file() and p.suffix.lower() == ".gguf" and _is_valid_gguf(p)),
        key=lambda p: p.stat().st_size,
        reverse=True,
    )
    mmproj = [p for p in ggufs if "mmproj" in p.name.lower()]
    weights = [p for p in ggufs if "mmproj" not in p.name.lower()]
    if not weights or not mmproj:
        return None
    # Prefer Q8_0 mmproj when multiple projectors exist (fits 8 GB VRAM cleanly).
    mmproj_best = next((p for p in mmproj if "q8_0" in p.name.lower()), mmproj[0])
    # Prefer Q4_K_M weight when multiple quantizations exist.
    weight_best = next((p for p in weights if "q4_k_m" in p.name.lower()), weights[0])
    return (weight_best, mmproj_best)


def _write_manifest(
    spec: str, model_file: str, mmproj_file: str, *, base_dir: Path | None = None, repo: str = ""
) -> None:
    d = model_dir(spec, base_dir)
    d.mkdir(parents=True, exist_ok=True)
    m_size = (d / model_file).stat().st_size if (d / model_file).is_file() else 0
    p_size = (d / mmproj_file).stat().st_size if (d / mmproj_file).is_file() else 0
    payload = {
        "spec": canonical_spec(spec),
        "repo": repo or MODELS[canonical_spec(spec)].repo,
        "model_file": model_file,
        "mmproj_file": mmproj_file,
        "size_bytes": m_size + p_size,
    }
    tmp = d / f"model.json.{os.getpid()}.tmp"
    tmp.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    os.replace(tmp, d / "model.json")


def hf_hosts() -> tuple[str, ...]:
    """Official Hugging Face first, then China mirror fallback (unless overridden)."""
    custom = os.environ.get("FREEFALL_HF_ENDPOINT", "").strip().rstrip("/")
    if custom:
        return (custom,)
    return (HF_OFFICIAL, HF_MIRROR_CN)


@dataclass(frozen=True)
class RemoteFile:
    filename: str
    size: int | None = None
    sha256: str | None = None


def _is_disk_full(exc: BaseException) -> bool:
    return getattr(exc, "errno", None) in (errno.ENOSPC, 28) or getattr(exc, "winerror", None) == 112


def _safe_filename(name: str) -> bool:
    if not name or "/" in name or "\\" in name or ".." in name:
        return False
    return all(ord(c) >= 32 and ord(c) != 127 for c in name)


def _pick_from_siblings(
    entry: GroundingModelSpec, siblings: list[dict[str, Any]]
) -> tuple[RemoteFile, RemoteFile] | None:
    by_name: dict[str, dict[str, Any]] = {}
    for item in siblings:
        rf = str(item.get("rfilename") or "").strip()
        if rf and rf.lower().endswith(".gguf") and _safe_filename(rf):
            by_name[rf] = item

    def to_rf(item: dict[str, Any]) -> RemoteFile:
        lfs = item.get("lfs") if isinstance(item.get("lfs"), dict) else {}
        oid = lfs.get("oid") or lfs.get("sha256")
        sha = str(oid).lower() if isinstance(oid, str) and len(oid) == 64 else None
        sz = lfs.get("size") or item.get("size")
        size = int(sz) if isinstance(sz, int) and sz > 0 else None
        return RemoteFile(filename=str(item["rfilename"]), size=size, sha256=sha)

    weight_item = next((by_name[c] for c in entry.model_candidates if c in by_name), None)
    if weight_item is None:
        weight_item = next(
            (v for k, v in by_name.items() if "mmproj" not in k.lower() and "q4_k_m" in k.lower()),
            None,
        )
    mmproj_item = next((by_name[c] for c in entry.mmproj_candidates if c in by_name), None)
    if mmproj_item is None:
        mmproj_candidates = [v for k, v in by_name.items() if "mmproj" in k.lower()]
        mmproj_item = next((v for v in mmproj_candidates if "q8_0" in v["rfilename"].lower()), None) or (
            mmproj_candidates[0] if mmproj_candidates else None
        )
    if weight_item is None or mmproj_item is None:
        return None
    return (to_rf(weight_item), to_rf(mmproj_item))


def resolve_remote_files(
    entry: GroundingModelSpec,
    client: httpx.Client,
    hosts: tuple[str, ...] | None = None,
) -> tuple[RemoteFile, RemoteFile]:
    """Resolve exact Q4_K_M + mmproj filenames (and LFS SHA-256/size) from Hub API."""
    for host in hosts or hf_hosts():
        try:
            r = client.get(f"{host}/api/models/{entry.repo}", params={"blobs": "true"}, timeout=15.0)
            if r.status_code == 200:
                data = r.json()
                siblings = data.get("siblings") if isinstance(data, dict) else None
                if isinstance(siblings, list):
                    picked = _pick_from_siblings(entry, siblings)
                    if picked is not None:
                        return picked
        except Exception:
            continue
    return (
        RemoteFile(filename=entry.model_candidates[0]),
        RemoteFile(filename=entry.mmproj_candidates[0]),
    )


def _download_one_resumable(
    client: httpx.Client,
    repo: str,
    rf: RemoteFile,
    dest: Path,
    *,
    hosts: tuple[str, ...],
    on_bytes: Callable[[int, int | None], None],
) -> None:
    """Download one GGUF file with HTTP Range `.resume` support and HF -> mirror fallback."""
    if not _safe_filename(rf.filename):
        raise LocalGroundingError(f"unsafe remote filename {rf.filename!r}")
    resume = dest.with_name(dest.name + _RESUME_SUFFIX)
    if _is_valid_gguf(dest):
        if rf.sha256 is None or _sha256_file(dest) == rf.sha256:
            resume.unlink(missing_ok=True)
            sz = dest.stat().st_size
            on_bytes(sz, sz)
            return

    last_err: Exception | None = None

    for host in hosts:
        url = f"{host}/{repo}/resolve/main/{rf.filename}"
        prev_written = -1
        for _attempt in range(MAX_RESUME_CONTINUATIONS):
            existing = resume.stat().st_size if resume.is_file() else 0
            if existing >= 4:
                try:
                    with resume.open("rb") as chk:
                        if chk.read(4) != GGUF_MAGIC:
                            resume.unlink(missing_ok=True)
                            existing = 0
                except OSError:
                    resume.unlink(missing_ok=True)
                    existing = 0
            headers = {"Range": f"bytes={existing}-"} if existing > 0 else {}
            try:
                with client.stream("GET", url, headers=headers, follow_redirects=True) as resp:
                    if resp.status_code == 416:
                        cr = resp.headers.get("Content-Range", "")
                        m = _UNSATISFIABLE_RANGE_RE.match(cr.strip())
                        if m and int(m.group(1)) == existing and existing > 0:
                            break
                        resume.unlink(missing_ok=True)
                        continue
                    if resp.status_code not in (200, 206):
                        last_err = LocalGroundingError(f"HTTP {resp.status_code} for {rf.filename} from {host}")
                        break
                    append = resp.status_code == 206 and existing > 0
                    if resp.status_code == 206:
                        cr = resp.headers.get("Content-Range", "")
                        cm = _CONTENT_RANGE_RE.match(cr.strip())
                        if not cm or int(cm.group(1)) != existing:
                            append = False
                            existing = 0
                        total_hint = int(cm.group(3)) if cm and cm.group(3).isdigit() else rf.size
                    else:
                        existing = 0
                        cl = resp.headers.get("Content-Length", "")
                        total_hint = int(cl) if cl.isdigit() else rf.size

                    mode = "ab" if append else "wb"
                    written = existing
                    since_flush = 0
                    last_flush = time.monotonic()
                    with resume.open(mode) as fh:
                        for chunk in resp.iter_bytes(CHUNK):
                            if not chunk:
                                continue
                            fh.write(chunk)
                            written += len(chunk)
                            since_flush += len(chunk)
                            now = time.monotonic()
                            if since_flush >= _FLUSH_BYTES or now - last_flush >= _FLUSH_INTERVAL_S:
                                fh.flush()
                                since_flush = 0
                                last_flush = now
                            on_bytes(written, total_hint)
                        fh.flush()

                    if total_hint is not None and written < total_hint:
                        if written <= prev_written:
                            last_err = LocalGroundingError(
                                f"short stream without progress for {rf.filename} from {host}"
                            )
                            break
                        prev_written = written
                        # Short stream with forward progress: keep `.resume` and continue from `written`.
                        continue
                    break
            except OSError as exc:
                if _is_disk_full(exc):
                    raise LocalGroundingError(
                        "Cannot save the grounding model: not enough disk space. "
                        "Free up space and try again. Partial progress was saved and will resume next time."
                    ) from exc
                last_err = exc
                progressed = resume.is_file() and resume.stat().st_size > existing
                if progressed:
                    prev_written = resume.stat().st_size
                    continue
                break
            except httpx.HTTPError as exc:
                last_err = exc
                # Try continuing if we made progress on this host; else fail over to next host.
                progressed = resume.is_file() and resume.stat().st_size > existing
                if progressed:
                    prev_written = resume.stat().st_size
                    continue
                break
        else:
            last_err = LocalGroundingError(f"too many interrupted resume attempts for {rf.filename}")
            continue

        if resume.is_file() and _is_valid_gguf(resume):
            if rf.sha256 is not None:
                got = _sha256_file(resume)
                if got != rf.sha256:
                    resume.unlink(missing_ok=True)
                    last_err = LocalGroundingError(
                        f"SHA-256 mismatch for {rf.filename} (got {got[:12]}..., expected {rf.sha256[:12]}...)"
                    )
                    continue
            os.replace(resume, dest)
            return
        if resume.is_file() and resume.stat().st_size > 0 and not _is_valid_gguf(resume):
            resume.unlink(missing_ok=True)
            last_err = LocalGroundingError(f"downloaded {rf.filename} is not a valid GGUF file")

    raise LocalGroundingError(f"failed to download {rf.filename}: {last_err or 'all sources failed'}")


def install(
    spec: str = DEFAULT,
    *,
    progress: Callable[[float], None] | None = None,
    base_dir: Path | None = None,
    transport: httpx.BaseTransport | None = None,
    hosts: tuple[str, ...] | None = None,
) -> tuple[Path, Path]:
    """Download `spec` (GGUF weights + mmproj) with official -> China mirror resume."""
    canon = canonical_spec(spec)
    entry = MODELS[canon]
    d = model_dir(canon, base_dir)
    d.mkdir(parents=True, exist_ok=True)
    use_hosts = hosts or hf_hosts()

    timeout = httpx.Timeout(connect=15.0, read=60.0, write=30.0, pool=15.0)
    with httpx.Client(timeout=timeout, transport=transport, headers={"User-Agent": "freefall-grounding/1"}) as client:
        weight_rf, mmproj_rf = resolve_remote_files(entry, client, hosts=use_hosts)
        mmproj_dest = d / mmproj_rf.filename
        weight_dest = d / weight_rf.filename

        def _existing_bytes(dest_path: Path) -> int:
            for cand in (dest_path, dest_path.with_name(dest_path.name + _RESUME_SUFFIX)):
                if cand.is_file():
                    try:
                        return cand.stat().st_size
                    except OSError:
                        pass
            return 0

        known_totals: dict[str, int] = {
            "weight": weight_rf.size or int(entry.approx_bytes * 0.82),
            "mmproj": mmproj_rf.size or int(entry.approx_bytes * 0.18),
        }
        done_bytes: dict[str, int] = {
            "weight": min(_existing_bytes(weight_dest), known_totals["weight"]),
            "mmproj": min(_existing_bytes(mmproj_dest), known_totals["mmproj"]),
        }
        last_pct = -1.0

        def emit_progress(slot: str, cur: int, total: int | None) -> None:
            nonlocal last_pct
            done_bytes[slot] = cur
            if total and total > 0:
                known_totals[slot] = total
            denom = max(1, known_totals["weight"] + known_totals["mmproj"])
            frac = min(0.99, (done_bytes["weight"] + done_bytes["mmproj"]) / denom)
            if progress and (frac - last_pct >= 0.01 or last_pct < 0):
                last_pct = frac
                progress(frac)

        _download_one_resumable(
            client,
            entry.repo,
            mmproj_rf,
            mmproj_dest,
            hosts=use_hosts,
            on_bytes=lambda c, t: emit_progress("mmproj", c, t),
        )
        _download_one_resumable(
            client,
            entry.repo,
            weight_rf,
            weight_dest,
            hosts=use_hosts,
            on_bytes=lambda c, t: emit_progress("weight", c, t),
        )
        _write_manifest(canon, weight_dest.name, mmproj_dest.name, base_dir=base_dir, repo=entry.repo)
        if progress:
            progress(1.0)
        return (weight_dest, mmproj_dest)


def import_model(
    spec: str,
    source: str | Path,
    *,
    progress: Callable[[float], None] | None = None,
    base_dir: Path | None = None,
) -> tuple[Path, Path]:
    """Import a locally downloaded GGUF + mmproj folder into Freefall's grounding model store."""
    canon = canonical_spec(spec)
    src = Path(source).expanduser()
    if not src.is_dir():
        raise LocalGroundingError(f"import path must be a folder containing a .gguf model and mmproj .gguf: {src}")
    pair = _discover_gguf_pair(src)
    if pair is None:
        raise LocalGroundingError(
            "folder must contain both a valid model .gguf and an mmproj .gguf file (GGUF header verified)"
        )
    src_weight, src_mmproj = pair
    d = model_dir(canon, base_dir)
    d.mkdir(parents=True, exist_ok=True)

    total = max(1, src_weight.stat().st_size + src_mmproj.stat().st_size)
    copied = 0
    for src_file in (src_mmproj, src_weight):
        dest = d / src_file.name
        if src_file.resolve() == dest.resolve():
            copied += src_file.stat().st_size
            if progress:
                progress(min(0.99, copied / total))
            continue
        tmp: Path | None = None
        try:
            with tempfile.NamedTemporaryFile(
                mode="wb", delete=False, dir=str(d), prefix=".import-", suffix=".part"
            ) as fout:
                tmp = Path(fout.name)
                with src_file.open("rb") as fin:
                    while buf := fin.read(CHUNK):
                        fout.write(buf)
                        copied += len(buf)
                        if progress:
                            progress(min(0.99, copied / total))
            os.replace(tmp, dest)
            dest.with_name(dest.name + _RESUME_SUFFIX).unlink(missing_ok=True)
        except OSError as exc:
            if tmp is not None:
                tmp.unlink(missing_ok=True)
            if _is_disk_full(exc):
                raise LocalGroundingError(
                    "Cannot import the grounding model: not enough disk space. Free up space and try again."
                ) from exc
            raise LocalGroundingError(f"failed to import {src_file.name}: {exc}") from exc
        except Exception:
            if tmp is not None:
                tmp.unlink(missing_ok=True)
            raise
    _write_manifest(canon, src_weight.name, src_mmproj.name, base_dir=base_dir)
    if progress:
        progress(1.0)
    return (d / src_weight.name, d / src_mmproj.name)


def remove(spec: str, *, base_dir: Path | None = None) -> None:
    canon = canonical_spec(spec)
    stop_server(canon)
    d = model_dir(canon, base_dir)
    if not d.exists():
        return
    last_err: OSError | None = None
    for attempt in range(4):
        try:
            shutil.rmtree(d)
            return
        except OSError as exc:
            last_err = exc
            if attempt < 3:
                time.sleep(0.2)
    raise LocalGroundingError(f"could not remove {canon}: {last_err}") from last_err


# ---------------------------------------------------------------------------
# Managed local llama-server runtime (127.0.0.1 loopback only, lazy start)
# ---------------------------------------------------------------------------


def llama_runtime_dir() -> Path:
    return Path.home() / ".freefall" / "llama-cpp"


def find_llama_server() -> Path | None:
    """Locate `llama-server` executable without installing anything at runtime."""
    env = os.environ.get("FREEFALL_LLAMA_SERVER", "").strip()
    if env:
        p = Path(env).expanduser()
        if p.is_file():
            return p
    names = ("llama-server.exe", "llama-server") if sys.platform == "win32" else ("llama-server",)
    rt_dir = llama_runtime_dir()
    for name in names:
        candidate = rt_dir / name
        if candidate.is_file():
            return candidate
    if rt_dir.is_dir():
        for name in names:
            for nested in sorted(rt_dir.glob(f"*/{name}")):
                if nested.is_file():
                    return nested
    for name in names:
        found = shutil.which(name)
        if found:
            return Path(found)
    return None


def runtime_available() -> bool:
    return find_llama_server() is not None


def _pick_free_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _read_log_tail(path: Path, max_chars: int = 800) -> str:
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
        return text[-max_chars:].strip()
    except OSError:
        return ""


@dataclass
class _RunningServer:
    spec: str
    port: int
    proc: subprocess.Popen[bytes]
    log_path: Path

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}/v1"

    def alive(self) -> bool:
        return self.proc.poll() is None


_SERVERS_LOCK = threading.Lock()
_START_LOCK = threading.Lock()
_SERVERS: dict[str, _RunningServer] = {}
_STOP_GEN = 0


def _terminate_proc(proc: subprocess.Popen) -> None:
    try:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                try:
                    proc.wait(timeout=1.0)
                except Exception:
                    pass
    except Exception:
        pass


def server_alive(spec: str) -> bool:
    canon = canonical_spec(spec)
    with _SERVERS_LOCK:
        srv = _SERVERS.get(canon)
        return srv is not None and srv.alive()


def stop_server(spec: str | None = None) -> None:
    """Stop one or all managed local `llama-server` child processes."""
    global _STOP_GEN
    with _SERVERS_LOCK:
        _STOP_GEN += 1
        if spec is None:
            targets = list(_SERVERS.keys())
        else:
            canon = canonical_spec(spec)
            targets = [canon] if canon in _SERVERS else []
        procs = []
        for key in targets:
            srv = _SERVERS.pop(key, None)
            if srv is not None:
                procs.append(srv.proc)
    for proc in procs:
        _terminate_proc(proc)


atexit.register(stop_server)


def ensure_server_running(
    spec: str,
    *,
    base_dir: Path | None = None,
    timeout_s: float = 60.0,
    port: int | None = None,
    spawn: Callable[..., subprocess.Popen] | None = None,
    health_check: Callable[[str], bool] | None = None,
) -> str:
    """Start (or reuse) a loopback `llama-server` for `spec` and return its `/v1` URL."""
    canon = canonical_spec(spec)
    with _START_LOCK:
        with _SERVERS_LOCK:
            start_gen = _STOP_GEN
            existing = _SERVERS.get(canon)
            if existing is not None and existing.alive():
                return existing.base_url
            if existing is not None:
                _SERVERS.pop(canon, None)
            # Keep at most one local grounding model loaded in GPU VRAM at a time.
            stale_procs = []
            for other_key in list(_SERVERS.keys()):
                other = _SERVERS.pop(other_key)
                stale_procs.append(other.proc)
        for p in stale_procs:
            _terminate_proc(p)

        pair = installed_paths(canon, base_dir)
        if pair is None:
            raise LocalGroundingError(
                f"local grounding model {canon!r} is not downloaded yet "
                f"(run `freefall grounding-model install {canon}` or download it in Settings > Models)"
            )
        weight_path, mmproj_path = pair
        exe = find_llama_server()
        if exe is None and spawn is None:
            raise LocalGroundingError(
                "llama-server runtime not found. Click Auto setup in Settings > Models, "
                "or install llama.cpp and set FREEFALL_LLAMA_SERVER."
            )

        chosen_port = int(port) if port is not None else _pick_free_loopback_port()
        log_dir = Path(base_dir) if base_dir is not None else (Path.home() / ".freefall")
        log_dir.mkdir(parents=True, exist_ok=True)
        log_path = log_dir / "grounding-server.log"
        # Use numeric 99 layers by default for broad llama.cpp compatibility across CUDA, Vulkan, and CPU builds.
        ngl = os.environ.get("FREEFALL_GROUNDING_NGL", "99").strip() or "99"
        cmd = [
            str(exe or "llama-server"),
            "--host",
            "127.0.0.1",
            "--port",
            str(chosen_port),
            "-m",
            str(weight_path),
            "--mmproj",
            str(mmproj_path),
            "-ngl",
            ngl,
            "-c",
            "4096",
            "--parallel",
            "1",
            "--no-webui",
        ]
        kwargs: dict[str, Any] = {
            "stdin": subprocess.DEVNULL,
        }
        if sys.platform == "win32":
            kwargs["creationflags"] = 0x0800_0000  # CREATE_NO_WINDOW

        log_fh = log_path.open("wb")
        try:
            kwargs["stdout"] = log_fh
            kwargs["stderr"] = subprocess.STDOUT
            proc = (spawn or subprocess.Popen)(cmd, **kwargs)
        except Exception as exc:
            log_fh.close()
            raise LocalGroundingError(f"failed to start llama-server: {exc}") from exc
        finally:
            log_fh.close()

        base_url = f"http://127.0.0.1:{chosen_port}/v1"
        health_url = f"http://127.0.0.1:{chosen_port}/health"

        def default_health(url: str) -> bool:
            try:
                # trust_env=False ensures HTTP_PROXY/ALL_PROXY (Clash/v2ray) never hijacks 127.0.0.1 health checks.
                with httpx.Client(timeout=1.5, trust_env=False) as hc:
                    r = hc.get(url)
                    return r.status_code == 200
            except Exception:
                return False

        probe = health_check or default_health
        deadline = time.monotonic() + max(0.5, float(timeout_s))
        ready = False
        try:
            while time.monotonic() < deadline:
                with _SERVERS_LOCK:
                    aborted = _STOP_GEN != start_gen
                if aborted:
                    _terminate_proc(proc)
                    raise LocalGroundingError("llama-server startup cancelled")
                if proc.poll() is not None:
                    tail = _read_log_tail(log_path)
                    raise LocalGroundingError(
                        f"llama-server exited early (code {proc.returncode}) while loading {canon}"
                        + (f": {tail}" if tail else "")
                    )
                if probe(health_url):
                    ready = True
                    break
                time.sleep(0.2)
        except BaseException:
            _terminate_proc(proc)
            raise

        if not ready:
            _terminate_proc(proc)
            raise LocalGroundingError(
                f"llama-server did not become ready on 127.0.0.1:{chosen_port} within {timeout_s:.0f} s"
            )

        srv = _RunningServer(spec=canon, port=chosen_port, proc=proc, log_path=log_path)
        with _SERVERS_LOCK:
            if _STOP_GEN != start_gen:
                _terminate_proc(proc)
                raise LocalGroundingError("llama-server startup cancelled")
            _SERVERS[canon] = srv
        return base_url


class LocalGroundingProvider:
    """Lazy-starting local `llama-server` vision provider implementing Freefall's `Provider` contract."""

    supports_images = True
    supports_audio_in = False

    def __init__(self, spec: str, config: Config | None = None, *, base_dir: Path | None = None) -> None:
        self.spec = canonical_spec(spec)
        self.model = MODELS[self.spec].name
        self.name = f"local-grounding:{self.spec}"
        self.coordinate_space = MODELS[self.spec].coordinate_space
        self._config = config or Config()
        self._base_dir = base_dir
        self._inner: OpenAICompatibleProvider | None = None
        self._inner_url: str = ""
        self.timing: StreamTiming | None = None

    def _ensure_inner(self) -> OpenAICompatibleProvider:
        url = ensure_server_running(self.spec, base_dir=self._base_dir)
        if self._inner is None or self._inner_url != url:
            self._inner_url = url
            self._inner = OpenAICompatibleProvider(
                model=self.spec,
                base_url=url,
                api_key=None,
                vendor="openai-compatible",
                reasoning_effort="none",
            )
        return self._inner

    async def stream(
        self,
        messages: list[Message],
        *,
        images: list[Frame] | tuple[Frame, ...] = (),
        tools: list[ToolSpec] | tuple[ToolSpec, ...] = (),
        max_tokens: int = 200,
        **_kw: Any,
    ):
        import asyncio

        for attempt in range(2):
            try:
                inner = await asyncio.to_thread(self._ensure_inner)
            except LocalGroundingError as exc:
                raise ProviderError(str(exc)) from exc
            yielded = False
            gen = inner.stream(messages, images=images, tools=tools, max_tokens=max_tokens, **_kw)
            try:
                async for delta in gen:
                    yielded = True
                    self.timing = inner.timing
                    yield delta
                return
            except ProviderError:
                # If llama-server crashed mid-turn before producing any token, restart once cleanly.
                if attempt == 0 and not yielded and not server_alive(self.spec):
                    self._inner = None
                    self._inner_url = ""
                    continue
                raise
            finally:
                self.timing = inner.timing
                aclose = getattr(gen, "aclose", None)
                if callable(aclose):
                    try:
                        await aclose()
                    except Exception:
                        pass
