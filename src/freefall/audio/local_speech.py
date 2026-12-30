"""Speech-to-text on this computer: a catalog of open models run locally via
ONNX Runtime (onnx-asr) or an optional local Qwen3-ASR PyTorch environment.

Specs: `parakeet:v3`, `canary:180m-flash`, `whisper:small`, `whisper:medium`,
`whisper:turbo` (alias `whisper:large-v3-turbo`), `qwen3-asr:0.6b`,
`qwen3-asr:1.7b`.
A model is fetched once with `freefall speech-model install <spec>`, pinned to
one revision and checked against the hashes below. Downloads try the official
Hugging Face hub first and fall back to the China mirror (`hf-mirror.com`)
automatically when the official source is unreachable or throttled. After that
nothing leaves the machine to transcribe.

ONNX models need the `local-stt` extra (onnx-asr, onnxruntime, numpy).
Freefall.dmg's brain ships with it (hashed in scripts/brain-lock.txt) and
install.sh adds it on Python 3.12 or 3.13. Qwen3-ASR models use an optional
local Python environment with `torch` and `qwen-asr`
(`FREEFALL_QWEN_ASR_PYTHON` or `~/.freefall/qwen-asr-venv`). Nothing installs
Python packages at runtime: only the model files are downloaded, each checked
against its SHA-256.
"""

from __future__ import annotations

import asyncio
import atexit
import errno
import hashlib
import importlib
import importlib.metadata
import importlib.util
import json
import locale
import os
import queue
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import wave
import zipfile
import zlib
from collections import deque
from dataclasses import dataclass
from functools import cache
from pathlib import Path
from typing import Callable, Iterable
from urllib.parse import urlsplit

import httpx

from ..config import _is_loopback
from .preprocess import AudioReport, preprocess_for_asr
from .sources import resample

RATE = 16_000
THREADS = 4  # more is slower for Parakeet on the machines measured
CHUNK = 1 << 20
_FLUSH_BYTES = 256 << 10  # flush every 256 KiB so hard kills (e.g. Windows Cancel) lose minimal progress
_FLUSH_INTERVAL_S = 5.0  # also flush on slow links so file mtime stays fresh
_STALE_PID_RESUME_S = 180.0  # > 3x read timeout: protects against Windows PID reuse after hard kill
MAX_RESUME_CONTINUATIONS = 16
HF_OFFICIAL = "https://huggingface.co"
HF_MIRROR_CN = "https://hf-mirror.com"
_RESUME_SUFFIX = ".resume"
_CONTENT_RANGE_RE = re.compile(r"^bytes\s+(\d+)-(\d+)/(\d+|\*)$", re.IGNORECASE)
_UNSATISFIABLE_RANGE_RE = re.compile(r"^bytes\s+\*/(\d+)$", re.IGNORECASE)
_ACTIVE_RESUMES_LOCK = threading.Lock()
_ACTIVE_RESUMES: set[Path] = set()
_QWEN_ASR_KIND = "qwen3-asr"
_QWEN_ASR_LANGUAGE = {
    "zh": "Chinese",
    "en": "English",
    "ja": "Japanese",
    "ko": "Korean",
    "de": "German",
    "fr": "French",
    "es": "Spanish",
    "pt": "Portuguese",
    "ru": "Russian",
    "it": "Italian",
    "ar": "Arabic",
    "hi": "Hindi",
    "nl": "Dutch",
    "pl": "Polish",
    "tr": "Turkish",
    "uk": "Ukrainian",
    "vi": "Vietnamese",
    "th": "Thai",
    "id": "Indonesian",
}
_QWEN_ASR_CONTEXT_ZH = (
    "记事本, 浏览器, 谷歌浏览器, Edge, Chrome, WPS, 微信, 钉钉, 标签页, 新建标签页, "
    "新窗口, 地址栏, 百度, 搜索, 打开, 关闭, 输入, 换行, 回车, 保存, 不保存, 确认, 取消, 停止, 设置, 任务管理器, 文件资源管理器"
)
_QWEN_ASR_CONTEXT_EN = (
    "Notepad, Browser, Chrome, Edge, WPS, Tab, New tab, New window, Address bar, Search, "
    "Open, Close, Type, Enter, Save, Cancel, Stop, Settings, Task Manager, File Explorer"
)
_QWEN_ASR_CONTEXT_MAX_CHARS = 400
# Only attach hotword context when the utterance has clear vocal energy; quiet
# ambient clips (-45 dBFS) otherwise tempt Qwen3-ASR into echoing the hotword list.
_QWEN_ASR_CONTEXT_MIN_SPEECH_DBFS = -36.0
_QWEN_ASR_CONTEXT_MIN_VOICED_RATIO = 0.25


_ECHO_PUNCT_SPLIT = re.compile(r"[,，、。！!？?;；:：]+")
_ECHO_WS_SPLIT = re.compile(r"[\s,，、。！!？?;；:：]+")


def is_qwen_context_echo(text: str, context: str, *, audio_s: float = 0.0, speech_dbfs: float = 0.0) -> bool:
    """True when Qwen3-ASR hallucinated by echoing its hotword `context` prompt or
    emitting an implausible character burst on very quiet audio.

    Uses exact comma/punctuation phrase overlap (preserving multi-word English
    hotwords like "New tab"), space-separated token overlap, and contiguous
    context-order runs rather than raw substring counting so natural multi-word
    commands (such as "打开谷歌浏览器新建标签页搜索百度") are never falsely rejected.
    """
    clean = " ".join((text or "").split()).strip()
    if not clean:
        return False
    if context:
        terms = [" ".join(t.split()).casefold() for t in context.split(",") if len(t.strip()) >= 2]
        if terms:
            term_set = set(terms)
            low = clean.casefold()
            phrases = [" ".join(p.split()) for p in _ECHO_PUNCT_SPLIT.split(low) if p.strip()]
            if len(phrases) >= 5:
                exact_phrases = sum(1 for p in phrases if p in term_set)
                if exact_phrases >= 5 and exact_phrases / len(phrases) >= 0.6:
                    return True
            tokens = [tok for tok in _ECHO_WS_SPLIT.split(low) if tok]
            if len(tokens) >= 5:
                exact_hits = sum(1 for tok in tokens if tok in term_set)
                if exact_hits >= 5 and exact_hits / len(tokens) >= 0.6:
                    return True
            # Detect verbatim contiguous runs of >= 4 consecutive context hotwords
            # (catches both full dumps and max_new_tokens-truncated prompt echoes).
            compact_text = "".join(tokens)
            if len(terms) >= 4 and len(compact_text) >= 8:
                for i in range(len(terms) - 3):
                    run = "".join(t.replace(" ", "") for t in terms[i : i + 4])
                    if len(run) >= 8 and run in compact_text:
                        return True
    if speech_dbfs < -38.0 and audio_s > 0 and len(clean) > max(24, int(audio_s * 20)):
        return True
    return False


def _primary_language_code(language_hint: str) -> str:
    raw = language_hint.strip().lower()
    if not raw:
        return ""
    return raw.split("-", 1)[0].split("_", 1)[0]


def qwen_asr_context(language_hint: str = "", data_dir: str | Path | None = None) -> str:
    """Build a compact desktop-control hotword context for Qwen3-ASR biasing.

    Prioritizes user-defined targets from ``custom_vocab.json`` in ``data_dir``
    ahead of curated desktop command terms, capped to keep decoder overhead negligible.
    """
    lang = _primary_language_code(language_hint)
    base = _QWEN_ASR_CONTEXT_EN if lang == "en" else _QWEN_ASR_CONTEXT_ZH if lang in ("", "zh") else ""
    parts: list[str] = []
    seen: set[str] = set()
    if data_dir is not None:
        try:
            from .vocab import load_vocab

            for _spoken, target in load_vocab(data_dir).items():
                clean = " ".join(ch for ch in str(target).strip().split() if ch)
                clean = "".join(c for c in clean if c >= " " and c not in "\r\n\t")
                if clean and clean.casefold() not in seen:
                    seen.add(clean.casefold())
                    parts.append(clean)
        except Exception:
            pass
    for raw_term in base.split(","):
        term = raw_term.strip()
        if term and term.casefold() not in seen:
            seen.add(term.casefold())
            parts.append(term)
    out = ""
    for term in parts:
        candidate = f"{out}, {term}" if out else term
        if len(candidate) > _QWEN_ASR_CONTEXT_MAX_CHARS:
            break
        out = candidate
    return out


NO_QWEN_ASR_RUNTIME = (
    "Qwen3-ASR requires an optional Python environment with torch and qwen-asr. "
    "Click Auto setup in Settings > Voice, run scripts/setup-qwen-asr.ps1, or set FREEFALL_QWEN_ASR_PYTHON."
)
QWEN_ASR_READY_MARKER = ".freefall-qwen-asr-ready"


if sys.platform == "win32":
    UNSUPPORTED = (
        "On-device speech needs Python 3.12 or 3.13; Freefall runs on "
        f"{sys.version_info[0]}.{sys.version_info[1]} here. Install Python 3.12 or 3.13 and rebuild the .venv."
    )
    NO_RUNTIME = (
        "On-device speech is not part of this brain (the local-stt extra). "
        "For a source install with Python 3.12 or 3.13, run: uv sync --extra local-stt (or make app)"
    )
else:
    UNSUPPORTED = (
        "On-device speech needs Python 3.12 or 3.13; Freefall runs on "
        f"{sys.version_info[0]}.{sys.version_info[1]} here. Install Python 3.13, delete the .venv folder in the Freefall folder, then run: make app"
    )
    NO_RUNTIME = (
        "On-device speech is not part of this brain (the local-stt extra). Freefall.dmg includes it; "
        "for a source install with Python 3.12 or 3.13, run in the Freefall folder: make app"
    )


class LocalSpeechError(RuntimeError):
    """The local model cannot run. The message is for the user."""


@dataclass(frozen=True)
class LocalModel:
    folder: str
    repo: str
    revision: str
    files: dict[str, tuple[str, int, str]]  # saved name: (name in the repo, bytes, sha256)
    kind: str  # onnx-asr's model type
    variant: str  # the file name suffix onnx-asr looks for
    languages: tuple[str, ...] = ()  # must be told the language, one of these; () detects it


MODELS = {
    "parakeet:v3": LocalModel(
        "parakeet-tdt-0.6b-v3-int8",
        "istupakov/parakeet-tdt-0.6b-v3-onnx",
        "676e7dfc730a954fba4463b3c03611ab513fa273",
        {
            "config.json": ("config.json", 131, "7bca5613d27a6afbd685bc7fed04a216e75370c5e62db1d14dbd97bbdc8b29cd"),
            "vocab.txt": ("vocab.txt", 93939, "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d"),
            "decoder_joint-model.int8.onnx": (
                "decoder_joint-model.int8.onnx",
                18202004,
                "eea7483ee3d1a30375daedc8ed83e3960c91b098812127a0d99d1c8977667a70",
            ),
            "encoder-model.int8.onnx": (
                "encoder-model.int8.onnx",
                652183999,
                "6139d2fa7e1b086097b277c7149725edbab89cc7c7ae64b23c741be4055aff09",
            ),
        },
        "nemo-conformer-tdt",
        "int8",
    ),
    # The int8 encoder invents text on CPUs without VNNI (Intel Macs), so this
    # pairs the full-precision encoder with the int8 decoder.
    "canary:180m-flash": LocalModel(
        "canary-180m-flash-mix",
        "istupakov/canary-180m-flash-onnx",
        "a5a8427ca53ed2a2f3e7ef61b7bb5fe9c77b50cb",
        {
            "config.json": ("config.json", 193, "9aaa81c1b2c812b338e9ad4fbe008ce5e8f0dea54adcf7730b5409af0e494734"),
            "vocab.txt": ("vocab.txt", 53555, "2dae6fc7815f9640645e0c765522b278ee0cef49b482d91f6913e334628d3e77"),
            "decoder-model.mix.onnx": (
                "decoder-model.int8.onnx",
                85230868,
                "ee46ef52e0c998483814808e6fac5e7bb004e1356aadd478b237fb15798fc5bd",
            ),
            "encoder-model.mix.onnx": (
                "encoder-model.onnx",
                497185209,
                "26bb3b5d51019dc52ab2896204e39544b1df38612c36a9f653db44380fa37bff",
            ),
        },
        "nemo-conformer-aed",
        "mix",
        ("en", "de", "es", "fr"),
    ),
    "whisper:small": LocalModel(
        "whisper-small-quantized",
        "onnx-community/whisper-small",
        "36050c46d777d46dc4b5f43f6d90574fc38f8732",
        {
            "config.json": ("config.json", 2227, "457854d452f17661e197d74aee12b8e74fb75ba30ebfaa7426d0d61ea1e08a18"),
            "vocab.json": ("vocab.json", 1036584, "50d6a919f0a0601d56a04eb583c780d18553aa388254ba3158eb6a00f13e2c1a"),
            "added_tokens.json": (
                "added_tokens.json",
                34604,
                "9715fd2243b6f06a5858b5e32950d2853f73dd5bc201aafcf76f5082a2d8acd1",
            ),
            "encoder_model_quantized.onnx": (
                "onnx/encoder_model_quantized.onnx",
                92326160,
                "a43a83f3c5361cd591cfa7c36f14b43cf7cb22f47a415cc14a8d557be800fa92",
            ),
            "decoder_model_merged_quantized.onnx": (
                "onnx/decoder_model_merged_quantized.onnx",
                156750845,
                "ec07c3cbb64172c39791e26ee870a65ac22b458c36722bfe2776b3dbf741e0c9",
            ),
        },
        "whisper",
        "quantized",
    ),
    "whisper:medium": LocalModel(
        "whisper-medium-quantized",
        "onnx-community/whisper-medium-ONNX",
        "d3978248a6b5de6df7ec29ddfbde3993845fa806",
        {
            "config.json": ("config.json", 1389, "6f05735b8279a8eaadf51b276909151687cb94dc6d1eb2a32e6e9bfd36ea1c49"),
            "vocab.json": ("vocab.json", 1036584, "50d6a919f0a0601d56a04eb583c780d18553aa388254ba3158eb6a00f13e2c1a"),
            "added_tokens.json": (
                "added_tokens.json",
                34604,
                "9715fd2243b6f06a5858b5e32950d2853f73dd5bc201aafcf76f5082a2d8acd1",
            ),
            "encoder_model_quantized.onnx": (
                "onnx/encoder_model_quantized.onnx",
                313154567,
                "2507d090bf9f1d468f4c1cef274aa34eda025894118f5476e24a0d80308a5315",
            ),
            "decoder_model_merged_quantized.onnx": (
                "onnx/decoder_model_merged_quantized.onnx",
                672556229,
                "a524f9f1759143e1a8ec3ca3559594ced7282e2061e23ef2fd602bf1813bbde1",
            ),
        },
        "whisper",
        "quantized",
    ),
    "whisper:turbo": LocalModel(
        "whisper-large-v3-turbo-quantized",
        "onnx-community/whisper-large-v3-turbo",
        "360ebcde2559d60bb474678be3c1de9ef347d01a",
        {
            "config.json": ("config.json", 1332, "35cd83669f75bc2867f3b3a4461850392d5e308cd6ea951c3700539883c28df1"),
            "vocab.json": ("vocab.json", 1036558, "e2aa043ef015641d363d8288e7c241c85e36a5c761fb303598e0710233344387"),
            "added_tokens.json": (
                "added_tokens.json",
                34648,
                "3c51f66c4c21f9e126970078f11ae77a78c74aee8df606ee9daba86e467108e0",
            ),
            "encoder_model_quantized.onnx": (
                "onnx/encoder_model_quantized.onnx",
                644822195,
                "d2f853dc3254fdc0079f55dd4433ea716ac98ec5574d3b475f288f2a77cebba9",
            ),
            "decoder_model_merged_quantized.onnx": (
                "onnx/decoder_model_merged_quantized.onnx",
                439936716,
                "61481bd3be3a445d5a4b9070e8f8b2c6cc4fbbbbdc9f0e7ed048a132b8b84e0d",
            ),
        },
        "whisper",
        "quantized",
    ),
    "qwen3-asr:0.6b": LocalModel(
        "qwen3-asr-0.6b",
        "Qwen/Qwen3-ASR-0.6B",
        "5eb144179a02acc5e5ba31e748d22b0cf3e303b0",
        {
            "config.json": ("config.json", 6193, "76d3ae4601ce939830b2517f4a6cadb86cc51316c3900af6b020b051c21a478c"),
            "generation_config.json": (
                "generation_config.json",
                142,
                "1da527824d81e07118facff437e03f2e24a23311e3bdeb2368973fe77e5f275c",
            ),
            "preprocessor_config.json": (
                "preprocessor_config.json",
                330,
                "45e120a4eda2c20c5d7f2ea9354e63536bf35e27aa573fb7cdf78017b378770d",
            ),
            "tokenizer_config.json": (
                "tokenizer_config.json",
                12487,
                "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c",
            ),
            "chat_template.json": (
                "chat_template.json",
                1161,
                "75a8cfca24f00de72d796fbfed6858fc9614ef3dabd8696684cc3bc03a9c58ff",
            ),
            "vocab.json": ("vocab.json", 2776833, "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"),
            "merges.txt": ("merges.txt", 1671853, "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5"),
            "model.safetensors": (
                "model.safetensors",
                1876091704,
                "79d6cbd4c98c7bbffe9db2edac07f56cd6637d0d5944b27f6c2b8353840323ea",
            ),
        },
        _QWEN_ASR_KIND,
        "safetensors",
    ),
    "qwen3-asr:1.7b": LocalModel(
        "qwen3-asr-1.7b",
        "Qwen/Qwen3-ASR-1.7B",
        "7278e1e70fe206f11671096ffdd38061171dd6e5",
        {
            "config.json": ("config.json", 6194, "2e74a751548b8ad7d7526d29365ad8144c345d8b412b1152d25dc6698452712f"),
            "generation_config.json": (
                "generation_config.json",
                142,
                "1da527824d81e07118facff437e03f2e24a23311e3bdeb2368973fe77e5f275c",
            ),
            "preprocessor_config.json": (
                "preprocessor_config.json",
                330,
                "45e120a4eda2c20c5d7f2ea9354e63536bf35e27aa573fb7cdf78017b378770d",
            ),
            "tokenizer_config.json": (
                "tokenizer_config.json",
                12487,
                "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c",
            ),
            "chat_template.json": (
                "chat_template.json",
                1161,
                "75a8cfca24f00de72d796fbfed6858fc9614ef3dabd8696684cc3bc03a9c58ff",
            ),
            "vocab.json": ("vocab.json", 2776833, "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"),
            "merges.txt": ("merges.txt", 1671853, "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5"),
            "model.safetensors.index.json": (
                "model.safetensors.index.json",
                64821,
                "f994739fe38e5210b9e3e8ce6c6307315e2ceac3cb630e7b7414d69dce520f60",
            ),
            "model-00001-of-00002.safetensors": (
                "model-00001-of-00002.safetensors",
                4220320824,
                "a4cd1f1a04d90b757dc7f7dd26254e69a013b19e80efe590a83c6a3bde8608d6",
            ),
            "model-00002-of-00002.safetensors": (
                "model-00002-of-00002.safetensors",
                478200688,
                "6e0b9d9e09e2e0238e7ef3cc8a484ab387e91b90f1900bedf88bc92d7929ccfc",
            ),
        },
        _QWEN_ASR_KIND,
        "safetensors",
    ),
}
ALIASES: dict[str, str] = {
    "whisper:large-v3-turbo": "whisper:turbo",
}
DEFAULT = "parakeet:v3"


def canonical_spec(spec: str) -> str:
    s = spec.strip()
    return ALIASES.get(s, s)


def is_local(spec: str) -> bool:
    return canonical_spec(spec) in MODELS


def is_qwen_asr(spec: str) -> bool:
    key = canonical_spec(spec)
    return key in MODELS and MODELS[key].kind == _QWEN_ASR_KIND


def _clean_hf_base(raw: str) -> str | None:
    """Validate an optional Hugging Face endpoint base URL (https or loopback http)."""
    s = raw.strip().rstrip("/")
    if not s or any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in s):
        return None
    try:
        parts = urlsplit(s)
        _ = parts.port  # validates 1..=65535 when an explicit port is present
    except ValueError:
        return None
    scheme = parts.scheme.lower()
    if scheme not in ("https", "http") or not parts.hostname:
        return None
    if parts.username or parts.password or parts.query or parts.fragment:
        return None
    if scheme == "http" and not _is_loopback(parts.hostname):
        return None
    return s


def _verify_download_redirect(response: httpx.Response) -> None:
    """Refuse HTTPS -> cleartext remote HTTP downgrade redirects during model downloads."""
    if not response.is_redirect:
        return
    location = response.headers.get("location", "").strip()
    if not location:
        return
    target = response.url.join(location)
    scheme = target.scheme.lower()
    if scheme not in ("https", "http") or not target.host:
        raise httpx.UnsupportedProtocol(f"Refused redirect to unsupported URL scheme: {scheme!r}")
    if response.url.scheme.lower() == "https" and scheme == "http" and not _is_loopback(target.host):
        raise httpx.UnsupportedProtocol("Refused cleartext HTTP downgrade redirect during speech model download")


def _pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if pid == os.getpid():
        return True
    if sys.platform == "win32":
        try:
            import ctypes

            kernel32 = ctypes.windll.kernel32
            PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
            STILL_ACTIVE = 259
            handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
            if not handle:
                return False
            try:
                code = ctypes.c_ulong(0)
                if not kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                    return False
                return code.value == STILL_ACTIVE
            finally:
                kernel32.CloseHandle(handle)
        except Exception:
            return True
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False


def _cleanup_stale_parts(folder: Path) -> None:
    """Delete orphaned `.pid<N>.part` files left behind by hard-killed installers (e.g. Windows Cancel)."""
    try:
        entries = list(folder.glob("*.part"))
    except OSError:
        return
    for part in entries:
        stem = part.name[:-5]  # strip ".part"
        marker = ".pid"
        idx = stem.rfind(marker)
        if idx < 0:
            continue
        pid_str = stem[idx + len(marker) :].split(".", 1)[0]
        if not pid_str.isdigit():
            continue
        if not _pid_alive(int(pid_str)):
            try:
                info = part.lstat()
            except OSError:
                continue
            if stat.S_ISREG(info.st_mode):
                try:
                    part.unlink(missing_ok=True)
                except OSError:
                    pass


def _extract_pid_marker(filename: str) -> int | None:
    marker = ".pid"
    idx = filename.rfind(marker)
    if idx < 0:
        return None
    pid_str = filename[idx + len(marker) :].split(".", 1)[0]
    return int(pid_str) if pid_str.isdigit() else None


def _is_resume_active(path: Path) -> bool:
    """Return True if `path` is currently owned by a live downloader in this or another process."""
    pid = _extract_pid_marker(path.name)
    if pid is None:
        return False
    if pid == os.getpid():
        with _ACTIVE_RESUMES_LOCK:
            return path in _ACTIVE_RESUMES
    if not _pid_alive(pid):
        return False
    # Guard against OS PID reuse after a hard kill / power loss: an active download flushes
    # at least every _FLUSH_INTERVAL_S (5 s) and times out reads after 60 s.
    try:
        age = time.time() - path.lstat().st_mtime
    except OSError:
        return False
    return age < _STALE_PID_RESUME_S


def _cleanup_obsolete_resumes(folder: Path, model: LocalModel) -> None:
    """Remove inactive `.resume` files that belong to an older revision, are empty, or exceed expected size."""
    expected_by_prefix = {f"{name}.{sha[:12]}.": size for name, (_, size, sha) in model.files.items()}
    try:
        entries = list(folder.glob(f"*{_RESUME_SUFFIX}"))
    except OSError:
        return
    for cand in entries:
        if _is_resume_active(cand):
            continue
        try:
            info = cand.lstat()
        except OSError:
            continue
        if not stat.S_ISREG(info.st_mode):
            continue
        matched_size = next(
            (sz for prefix, sz in expected_by_prefix.items() if cand.name.startswith(prefix)),
            None,
        )
        if matched_size is None or info.st_size <= 0 or info.st_size > matched_size:
            try:
                cand.unlink(missing_ok=True)
            except OSError:
                pass


def _cleanup_resumes_for_file(folder: Path, name: str, sha: str, *, keep: Path | None = None) -> None:
    """Delete inactive `.resume` files for `(name, sha)` (e.g. after the final file is verified)."""
    prefix = f"{name}.{sha[:12]}."
    try:
        entries = list(folder.glob(f"{prefix}*{_RESUME_SUFFIX}"))
    except OSError:
        return
    for cand in entries:
        if keep is not None and cand == keep:
            continue
        if _is_resume_active(cand):
            continue
        try:
            info = cand.lstat()
        except OSError:
            continue
        if stat.S_ISREG(info.st_mode):
            try:
                cand.unlink(missing_ok=True)
            except OSError:
                pass


def _claim_resume_file(folder: Path, name: str, size: int, sha: str) -> tuple[Path, int]:
    """Claim the largest inactive `.resume` file for `(name, sha)` or allocate a new active path.

    The returned path is registered in `_ACTIVE_RESUMES`; callers MUST release it via
    `_release_resume_file()` in a `finally` block.
    """
    prefix = f"{name}.{sha[:12]}."
    candidates: list[tuple[int, Path]] = []
    try:
        entries = list(folder.glob(f"{prefix}*{_RESUME_SUFFIX}"))
    except OSError:
        entries = []
    for cand in entries:
        if _is_resume_active(cand):
            continue
        try:
            info = cand.lstat()
        except OSError:
            continue
        if not stat.S_ISREG(info.st_mode):
            continue
        if info.st_size <= 0 or info.st_size > size:
            try:
                cand.unlink(missing_ok=True)
            except OSError:
                pass
            continue
        candidates.append((info.st_size, cand))

    candidates.sort(key=lambda item: item[0], reverse=True)
    pid = os.getpid()

    for cand_size, cand in candidates:
        active = folder / f"{prefix}pid{pid}.{secrets.token_hex(4)}{_RESUME_SUFFIX}"
        with _ACTIVE_RESUMES_LOCK:
            _ACTIVE_RESUMES.add(active)
        try:
            os.rename(cand, active)
        except OSError:
            with _ACTIVE_RESUMES_LOCK:
                _ACTIVE_RESUMES.discard(active)
            continue
        _cleanup_resumes_for_file(folder, name, sha, keep=active)
        return active, cand_size

    active = folder / f"{prefix}pid{pid}.{secrets.token_hex(4)}{_RESUME_SUFFIX}"
    with _ACTIVE_RESUMES_LOCK:
        _ACTIVE_RESUMES.add(active)
    return active, 0


def _release_resume_file(path: Path, *, delete: bool = False) -> None:
    """Release ownership of an active `.resume` path.

    Deletes the file if requested or empty; otherwise detaches it from the current PID
    (`.pid<N>.` -> `.saved.`) so future runs are immune to OS PID reuse.
    """
    try:
        if delete:
            path.unlink(missing_ok=True)
        else:
            try:
                info = path.lstat()
            except OSError:
                info = None
            if info is not None and stat.S_ISREG(info.st_mode):
                if info.st_size <= 0:
                    path.unlink(missing_ok=True)
                else:
                    idx = path.name.rfind(".pid")
                    if idx >= 0:
                        detached = path.with_name(f"{path.name[:idx]}.saved.{secrets.token_hex(4)}{_RESUME_SUFFIX}")
                        try:
                            os.rename(path, detached)
                        except OSError:
                            pass
    except OSError:
        pass
    finally:
        with _ACTIVE_RESUMES_LOCK:
            _ACTIVE_RESUMES.discard(path)


@dataclass
class _StreamState:
    offset: int
    overflowed: bool = False


def _write_stream_chunks(
    f,
    resp: httpx.Response,
    *,
    state: _StreamState,
    max_end: int,
    digest: hashlib._Hash,
    done: int,
    total: int,
    report_progress: Callable[..., None],
) -> None:
    """Stream `resp.iter_bytes()` into `f` up to `max_end`, updating `state`, `digest`, and progress in lockstep.

    Flushes periodically so hard kills lose minimal work; on mid-stream HTTPError, `state.offset`
    and `digest` remain exact for every written chunk without needing to re-hash from disk.
    """
    unflushed = 0
    last_flush = time.monotonic()
    for chunk in resp.iter_bytes():
        if not chunk:
            continue
        if state.offset + len(chunk) > max_end:
            state.overflowed = True
            return
        f.write(chunk)
        unflushed += len(chunk)
        now = time.monotonic()
        if unflushed >= _FLUSH_BYTES or (now - last_flush) >= _FLUSH_INTERVAL_S:
            f.flush()
            unflushed = 0
            last_flush = now
        digest.update(chunk)
        state.offset += len(chunk)
        report_progress((done + state.offset) / total, allow_complete=False)


def _raise_download_error(
    name: str,
    *,
    status_codes: list[int],
    transport_errors: list[httpx.HTTPError],
    integrity_failures: int,
    incomplete_transfers: int,
    last_error: tuple[str, object] | None,
    has_partial: bool,
) -> None:
    resume_note = " Partial progress was saved and will resume next time." if has_partial else ""
    if status_codes and not transport_errors and integrity_failures == 0 and incomplete_transfers == 0:
        if all(code in (404, 410) for code in status_codes):
            raise LocalSpeechError(
                f"Download failed (HTTP {status_codes[0]}): model files were not found upstream. "
                "Update Freefall or choose another speech model."
            )
        raise LocalSpeechError(
            f"Download failed (HTTP {status_codes[-1]}). Check your connection and try again.{resume_note}"
        )
    if integrity_failures > 0 and not status_codes and not transport_errors and incomplete_transfers == 0:
        raise LocalSpeechError(f"The downloaded file {name} is not the expected one. Try again.")
    if last_error is not None and last_error[0] == "status":
        raise LocalSpeechError(
            f"Download failed (HTTP {last_error[1]}). Check your connection and try again.{resume_note}"
        )
    if transport_errors:
        exc = transport_errors[-1]
        proxy = f" {exc}" if "proxy in " in str(exc) else ""
        raise LocalSpeechError(
            f"Download failed ({type(exc).__name__}).{proxy} Check your connection and try again.{resume_note}"
        ) from exc
    if incomplete_transfers > 0:
        raise LocalSpeechError(
            f"Download failed (incomplete transfer). Check your connection and try again.{resume_note}"
        )
    if status_codes:
        raise LocalSpeechError(
            f"Download failed (HTTP {status_codes[-1]}). Check your connection and try again.{resume_note}"
        )
    raise LocalSpeechError(f"The downloaded file {name} is not the expected one. Try again.")


def _parse_content_range(header: str) -> tuple[int, int, int | None] | None:
    """Parse RFC 9110 `Content-Range: bytes <start>-<end>/<total|*>`. Returns None if invalid."""
    m = _CONTENT_RANGE_RE.match(header.strip())
    if not m:
        return None
    start = int(m.group(1))
    end = int(m.group(2))
    total = None if m.group(3) == "*" else int(m.group(3))
    if start < 0 or end < start:
        return None
    if total is not None and (total <= 0 or end >= total):
        return None
    return start, end, total


def _parse_unsatisfiable_total(header: str) -> int | None:
    """Parse `Content-Range: bytes */<total>` from an HTTP 416 response."""
    m = _UNSATISFIABLE_RANGE_RE.match(header.strip())
    return int(m.group(1)) if m else None


def _uncompressed_content_length(resp: httpx.Response) -> int | None:
    """Return non-negative Content-Length when the response has no non-identity Content-Encoding."""
    ce = resp.headers.get("content-encoding", "").strip().lower()
    if ce and ce != "identity":
        return None
    cl = resp.headers.get("content-length")
    if cl is None:
        return None
    try:
        val = int(cl.strip())
    except ValueError:
        return None
    return val if val >= 0 else None


def _hash_partial_file(path: Path, expected_size: int) -> tuple[hashlib._Hash, int] | None:
    """Stream-hash an existing `.resume` file. Returns `(sha256, bytes)` or `None` if invalid/unreadable."""
    digest, got = hashlib.sha256(), 0
    try:
        with path.open("rb") as f:
            while chunk := f.read(CHUNK):
                got += len(chunk)
                if got > expected_size:
                    return None
                digest.update(chunk)
    except OSError:
        return None
    return digest, got


def _verify_existing_file(path: Path, expected_size: int, expected_sha: str, on_bytes: Callable[[int], None]) -> bool:
    """Verify an already-present target file in place (no duplicate disk copy)."""
    try:
        info = path.stat()
        if not stat.S_ISREG(info.st_mode) or info.st_size != expected_size:
            return False
        digest, got = hashlib.sha256(), 0
        with path.open("rb") as f:
            while chunk := f.read(CHUNK):
                got += len(chunk)
                if got > expected_size:
                    return False
                digest.update(chunk)
                on_bytes(got)
        return got == expected_size and digest.hexdigest() == expected_sha
    except OSError:
        return False


def download_bases() -> list[str]:
    """Ordered Hugging Face base URLs: optional HF_ENDPOINT, official hub, then China mirror."""
    bases: list[str] = []
    if custom := _clean_hf_base(os.environ.get("HF_ENDPOINT", "")):
        bases.append(custom)
    for base in (HF_OFFICIAL, HF_MIRROR_CN):
        if base not in bases:
            bases.append(base)
    return bases


def models_root() -> Path:
    root = os.environ.get("FREEFALL_MODELS_DIR")
    if root:
        return Path(root).expanduser()
    if sys.platform == "darwin":
        return Path.home() / "Library/Application Support/Freefall/models"
    return Path.home() / ".freefall/models"


def model_dir(spec: str) -> Path:
    return models_root() / MODELS[canonical_spec(spec)].folder


def _venv_has_qwen_asr(python_exe: Path) -> bool:
    """Fast filesystem check that an isolated qwen-asr-venv completed setup."""
    venv_root = python_exe.parent.parent
    site_dirs = [venv_root / "Lib" / "site-packages"]
    lib_dir = venv_root / "lib"
    if lib_dir.is_dir():
        site_dirs.extend(p / "site-packages" for p in lib_dir.glob("python*") if (p / "site-packages").is_dir())
    existing_sites = [sp for sp in site_dirs if sp.is_dir()]
    if (venv_root / QWEN_ASR_READY_MARKER).is_file() and existing_sites:
        return True
    for sp in existing_sites:
        has_torch = (sp / "torch").is_dir()
        has_qwen = (sp / "qwen_asr").is_dir() or (sp / "qwen_asr.py").is_file()
        if has_torch and has_qwen:
            return True
    return False


def find_qwen_asr_python() -> str | None:
    """Return a Python executable capable of running qwen_asr_worker, or None."""
    env_py = os.environ.get("FREEFALL_QWEN_ASR_PYTHON", "").strip()
    if env_py:
        p = Path(env_py).expanduser()
        if p.is_file():
            return str(p)
        return None
    venv_bin = "Scripts/python.exe" if sys.platform == "win32" else "bin/python"
    candidates = [
        models_root().parent / "qwen-asr-venv" / venv_bin,
        Path.home() / ".freefall" / "qwen-asr-venv" / venv_bin,
    ]
    for cand in candidates:
        if cand.is_file() and _venv_has_qwen_asr(cand):
            return str(cand)
    try:
        if importlib.util.find_spec("qwen_asr") is not None and importlib.util.find_spec("torch") is not None:
            return sys.executable
    except Exception:
        return None
    return None


def qwen_asr_runtime_available() -> bool:
    return find_qwen_asr_python() is not None


def other_copies() -> list[Path]:
    """Model folders of another app that may hold the same files (Handy)."""
    return [Path.home() / "Library/Application Support/com.pais.handy/models"] if sys.platform == "darwin" else []


def python_supported() -> bool:
    """The versions the extra's pins have wheels for (pyproject.toml)."""
    return (3, 12) <= sys.version_info[:2] < (3, 14)


_runtime_lock = threading.Lock()


@cache
def _runtime_imports() -> bool:
    """Check once per brain, without loading a model or retrying broken native imports on every utterance (#2533)."""
    try:
        for module in ("numpy", "onnx_asr", "onnxruntime"):
            importlib.import_module(module)
    except Exception:
        # Native extensions / DLLs can fail to load even after a complete install.
        return False
    return True


def runtime_available() -> bool:
    """Whether the `local-stt` extra is installed and its native libraries load (#2533)."""
    if not python_supported():
        return False
    # pip and uv write INSTALLER last. Avoid importing a partial installation.
    try:
        if not all(
            importlib.metadata.distribution(d).read_text("INSTALLER") for d in ("onnx-asr", "onnxruntime", "numpy")
        ):
            return False
    except importlib.metadata.PackageNotFoundError:
        return False
    with _runtime_lock:
        return _runtime_imports()


def problem(spec: str) -> str | None:
    """Why this model cannot run now and what to do about it, or None."""
    key = canonical_spec(spec)
    fix = f"Download it in Settings > Voice, or run: freefall speech-model install {key}"
    if is_qwen_asr(key):
        if not installed(key):
            return f"The speech model {key} is not downloaded. {fix}"
        if not qwen_asr_runtime_available():
            return NO_QWEN_ASR_RUNTIME
        return None
    if not python_supported():
        return UNSUPPORTED
    if not runtime_available():
        return NO_RUNTIME
    if not installed(key):
        return f"The speech model {key} is not downloaded. {fix}"
    return None


# Parakeet detects these languages but accepts no forced language option (#3645).
_PARAKEET_V3_LANGUAGES = frozenset("en es fr de bg hr cs da nl et fi el hu it lv lt mt pl pt ro sk sl sv ru uk".split())
_QWEN_ASR_LANGUAGES = frozenset(
    "zh yue en ja ko fr de es pt it ru ar vi th id tr hi nl pl sv cs ro hu el fi da no uk ms".split()
)


def _whisper_languages(spec: str) -> set[str]:
    key = canonical_spec(spec)
    tokens = json.loads((model_dir(key) / "added_tokens.json").read_text(encoding="utf-8"))
    if not isinstance(tokens, dict):
        raise ValueError("invalid Whisper token table")
    return {t[2:-2] for t in tokens if re.fullmatch(r"<\|[a-z]{2,3}\|>", t)}


def downloaded(exclude: str = "", *, language_hint: str = "") -> str | None:
    """Prefer a ready local model covering the spoken language. Keep catalog
    order on ties, on automatic detection and when no model matches (#3645)."""
    from .stt import normalize_language

    try:
        code = normalize_language(language_hint)
    except ValueError:
        code = ""
    skip = canonical_spec(exclude) if exclude else ""
    first: str | None = None
    for spec, model in MODELS.items():
        if spec == skip or problem(spec) is not None:
            continue
        first = first or spec
        if not code or code in model.languages:
            return spec
        if spec == "parakeet:v3" and code in _PARAKEET_V3_LANGUAGES:
            return spec
        if is_qwen_asr(spec) and code in _QWEN_ASR_LANGUAGES:
            return spec
        if model.kind == "whisper":
            try:
                if code in _whisper_languages(spec):
                    return spec
            except (OSError, ValueError):
                continue
    return first


_FileState = tuple[tuple[Path, int, int, int, int], ...]


def _file_state(spec: str) -> _FileState | None:
    """Identify the installed files without rehashing weights on every utterance (#3475)."""
    key = canonical_spec(spec)
    folder = model_dir(key)
    files: list[tuple[Path, int, int, int, int]] = []
    for name, (_, size, _) in MODELS[key].files.items():
        path = folder / name
        try:
            info = path.stat()
        except OSError:
            return None
        if not stat.S_ISREG(info.st_mode) or info.st_size != size:
            return None
        files.append((path, info.st_dev, info.st_ino, info.st_mtime_ns, info.st_ctime_ns))
    return tuple(files)


def installed(spec: str) -> bool:
    """Sizes only: the hashes were checked when the files were written."""
    return _file_state(spec) is not None


def _mb_hint(size: int) -> str:
    """Add a decimal estimate for large files alongside the exact byte count (#3472)."""
    return f" ({size / 1_000_000:.1f} MB)" if size >= 1_000_000 else ""


def _check_install_space(folder: Path, model: LocalModel) -> None:
    """Reject a definite shortfall before copying or requesting the first file (#3472)."""
    try:
        free = shutil.disk_usage(folder).free
        needed = sum(size for name, (_, size, _) in model.files.items() if not (folder / name).exists())
    except OSError:
        return
    if free < needed:
        shortfall = needed - free
        raise LocalSpeechError(
            f"Not enough disk space for the speech model. Missing files need {needed} bytes{_mb_hint(needed)}, "
            f"{free} bytes{_mb_hint(free)} are free. Free at least {shortfall} more bytes{_mb_hint(shortfall)} "
            "and try again."
        )


def partial_progress(spec: str) -> float:
    """Return resumable download progress in `(0.0, 0.99]` when partial model files exist on disk, else `0.0`.

    Fast metadata-only scan (no hashing) for `speech-model status`.
    """
    key = canonical_spec(spec)
    if key not in MODELS or installed(key):
        return 0.0
    model = MODELS[key]
    folder = model_dir(key)
    if not folder.is_dir():
        return 0.0
    total = sum(size for _, size, _ in model.files.values())
    if total <= 0:
        return 0.0
    have = 0
    for name, (_, size, sha) in model.files.items():
        target = folder / name
        try:
            info = target.lstat()
            if stat.S_ISREG(info.st_mode) and info.st_size == size:
                have += size
                continue
        except OSError:
            pass
        best = 0
        prefix = f"{name}.{sha[:12]}."
        try:
            for cand in folder.iterdir():
                cname = cand.name
                if not (cname.startswith(prefix) and cname.endswith(_RESUME_SUFFIX)):
                    continue
                try:
                    cinfo = cand.lstat()
                except OSError:
                    continue
                if stat.S_ISREG(cinfo.st_mode) and 0 < cinfo.st_size <= size:
                    best = max(best, cinfo.st_size)
        except OSError:
            continue
        have += best
    if have <= 0:
        return 0.0
    return min(0.99, have / total)


def install(
    spec: str,
    progress: Callable[[float], None] = lambda _: None,
    *,
    copies: Iterable[Path] | None = None,
    http: httpx.Client | None = None,
) -> Path:
    """Copy or download the model with HTTP Range resume support.

    Tries the official Hugging Face hub first and falls back to the China mirror
    automatically on network/HTTP/integrity failure. Partial downloads are kept
    in revision/hash-bound `.resume` files so interrupted or cancelled downloads
    resume from the last written byte on the next run. A file appears under its
    final name only after its full SHA-256 matches, so a stopped download never
    looks installed.
    """
    key = canonical_spec(spec)
    model = MODELS[key]
    folder = model_dir(key)
    try:
        folder.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise LocalSpeechError(f"Cannot create the speech model folder: {exc.strerror or exc}") from exc
    _cleanup_stale_parts(folder)
    _cleanup_obsolete_resumes(folder, model)
    _check_install_space(folder, model)
    total = sum(size for _, size, _ in model.files.values())
    done = 0
    current_offset = 0
    high_water = 0.0

    def report_progress(value: float, *, allow_complete: bool = False) -> None:
        nonlocal high_water
        ceiling = 1.0 if allow_complete else 0.99
        clamped = min(ceiling, max(high_water, value))
        if clamped > high_water or (high_water == 0.0 and clamped == 0.0):
            high_water = clamped
            progress(clamped)

    from ..system_proxy import sync_client

    bases = download_bases()
    client = http or sync_client(
        follow_redirects=True,
        headers={"User-Agent": "freefall-speech-model/1.0"},
        event_hooks={"response": [_verify_download_redirect]},
        timeout=httpx.Timeout(connect=8.0, read=60.0, write=30.0, pool=30.0),
    )
    pid = os.getpid()
    try:
        for name, (remote, size, sha) in model.files.items():
            target = folder / name
            current_offset = 0

            def save_copy(chunks: Iterable[bytes], target=target, name=name, size=size, sha=sha, done=done) -> bool:
                digest, got = hashlib.sha256(), 0
                fd, temp_path = tempfile.mkstemp(prefix=f"{target.name}.pid{pid}.", suffix=".part", dir=folder)
                part = Path(temp_path)
                try:
                    with os.fdopen(fd, "wb") as f:
                        for chunk in chunks:
                            got += len(chunk)
                            if got > size:
                                return False
                            f.write(chunk)
                            digest.update(chunk)
                            report_progress((done + got) / total, allow_complete=False)
                    if got != size or digest.hexdigest() != sha:
                        return False
                    _replace_file(part, target)
                    _cleanup_resumes_for_file(folder, name, sha)
                    report_progress((done + size) / total, allow_complete=True)
                    return True
                finally:
                    part.unlink(missing_ok=True)

            def read_copy(path: Path) -> Iterable[bytes]:
                # An unreadable optional copy should fall back to a verified download.
                # Any partial read fails the size/hash check in save_copy().
                try:
                    with path.open("rb") as f:
                        while chunk := f.read(CHUNK):
                            yield chunk
                except OSError:
                    return

            def usable_copy(path: Path, expected_size: int) -> bool:
                try:
                    info = path.stat()
                    return stat.S_ISREG(info.st_mode) and info.st_size == expected_size
                except OSError:
                    return False

            # 1) Reuse an already-verified target file in place (no double disk space for GB weights).
            ok = _verify_existing_file(
                target,
                size,
                sha,
                lambda got, d=done: report_progress((d + got) / total, allow_complete=False),
            )
            if ok:
                _cleanup_resumes_for_file(folder, name, sha)
                report_progress((done + size) / total, allow_complete=True)
            else:
                # 2) Reuse an optional copy from another local app folder (e.g. Handy).
                other_sources = [d / model.folder / remote for d in (other_copies() if copies is None else copies)]
                ok = any(usable_copy(path, size) and save_copy(read_copy(path)) for path in other_sources)

            if not ok:
                # 3) Resumable HTTP download with official -> China mirror failover.
                active, existing_size = _claim_resume_file(folder, name, size, sha)
                delete_active = False
                offset = 0
                digest = hashlib.sha256()
                try:
                    if existing_size > 0:
                        hashed = _hash_partial_file(active, size)
                        if hashed is None:
                            active.unlink(missing_ok=True)
                        else:
                            digest, offset = hashed
                            if offset == size:
                                if digest.hexdigest() == sha:
                                    _replace_file(active, target)
                                    _cleanup_resumes_for_file(folder, name, sha)
                                    report_progress((done + size) / total, allow_complete=True)
                                    ok = True
                                else:
                                    # Completed partial file failed SHA-256: purge and start clean.
                                    active.unlink(missing_ok=True)
                                    offset = 0
                                    digest = hashlib.sha256()
                            elif offset > 0:
                                report_progress((done + offset) / total, allow_complete=False)
                    current_offset = offset

                    if not ok:
                        status_codes: list[int] = []
                        transport_errors: list[httpx.HTTPError] = []
                        integrity_failures = 0
                        incomplete_transfers = 0
                        last_error: tuple[str, object] | None = None

                        for idx, base in enumerate(list(bases)):
                            url = f"{base}/{model.repo}/resolve/{model.revision}/{remote}"
                            # True whenever `active` holds bytes inherited from disk or an earlier mirror.
                            resumed_from_prior = offset > 0
                            clean_restarted = False
                            continuations = 0

                            while True:
                                req_start_offset = offset
                                current_offset = offset
                                req_headers = (
                                    {"Range": f"bytes={offset}-", "Accept-Encoding": "identity"} if offset > 0 else {}
                                )
                                try:
                                    with client.stream("GET", url, headers=req_headers) as resp:
                                        if resp.status_code == 416 and offset > 0:
                                            unsat_total = _parse_unsatisfiable_total(
                                                resp.headers.get("content-range", "")
                                            )
                                            if unsat_total is not None and unsat_total != size:
                                                integrity_failures += 1
                                                last_error = ("integrity", None)
                                                break
                                            if not clean_restarted:
                                                active.unlink(missing_ok=True)
                                                offset = 0
                                                current_offset = 0
                                                digest = hashlib.sha256()
                                                resumed_from_prior = False
                                                clean_restarted = True
                                                continuations = 0
                                                continue
                                            resp.raise_for_status()

                                        resp.raise_for_status()

                                        if resp.status_code == 206 and offset > 0:
                                            ce = resp.headers.get("content-encoding", "").strip().lower()
                                            if ce and ce != "identity":
                                                integrity_failures += 1
                                                last_error = ("integrity", None)
                                                break
                                            cr = _parse_content_range(resp.headers.get("content-range", ""))
                                            if cr is None:
                                                integrity_failures += 1
                                                last_error = ("integrity", None)
                                                break
                                            cr_start, cr_end, cr_total = cr
                                            if (
                                                cr_start != offset
                                                or cr_end >= size
                                                or (cr_total is not None and cr_total != size)
                                            ):
                                                integrity_failures += 1
                                                last_error = ("integrity", None)
                                                break
                                            cl = _uncompressed_content_length(resp)
                                            if cl is not None and cl != (cr_end - cr_start + 1):
                                                integrity_failures += 1
                                                last_error = ("integrity", None)
                                                break

                                            start_offset = offset
                                            start_digest = digest.copy()
                                            stream_state = _StreamState(offset)
                                            try:
                                                with active.open("r+b") as f:
                                                    f.seek(offset)
                                                    f.truncate(offset)
                                                    _write_stream_chunks(
                                                        f,
                                                        resp,
                                                        state=stream_state,
                                                        max_end=cr_end + 1,
                                                        digest=digest,
                                                        done=done,
                                                        total=total,
                                                        report_progress=report_progress,
                                                    )
                                                    if stream_state.overflowed:
                                                        f.truncate(start_offset)
                                                        f.flush()
                                                        stream_state.offset = start_offset
                                                        digest = start_digest
                                            finally:
                                                offset = stream_state.offset
                                                current_offset = offset
                                            if stream_state.overflowed:
                                                integrity_failures += 1
                                                last_error = ("integrity", None)
                                                break
                                            if offset < size:
                                                if offset > start_offset and continuations < MAX_RESUME_CONTINUATIONS:
                                                    continuations += 1
                                                    continue
                                                incomplete_transfers += 1
                                                last_error = ("incomplete", None)
                                                break

                                        elif resp.status_code == 200:
                                            cl = _uncompressed_content_length(resp)
                                            if cl is not None and cl != size:
                                                integrity_failures += 1
                                                last_error = ("integrity", None)
                                                break
                                            if offset == 0:
                                                stream_state = _StreamState(0)
                                                try:
                                                    with active.open("wb") as f:
                                                        _write_stream_chunks(
                                                            f,
                                                            resp,
                                                            state=stream_state,
                                                            max_end=size,
                                                            digest=digest,
                                                            done=done,
                                                            total=total,
                                                            report_progress=report_progress,
                                                        )
                                                finally:
                                                    offset = stream_state.offset
                                                    current_offset = offset
                                                if stream_state.overflowed:
                                                    active.unlink(missing_ok=True)
                                                    offset = 0
                                                    current_offset = 0
                                                    digest = hashlib.sha256()
                                                    integrity_failures += 1
                                                    last_error = ("integrity", None)
                                                    break
                                                if offset < size:
                                                    if offset > 0 and continuations < MAX_RESUME_CONTINUATIONS:
                                                        continuations += 1
                                                        continue
                                                    incomplete_transfers += 1
                                                    last_error = ("incomplete", None)
                                                    break
                                            else:
                                                # Server ignored Range and sent 200 OK from byte 0:
                                                # stream into a sibling .part file so existing `.resume` progress
                                                # is never lost if this full transfer aborts or fails SHA-256.
                                                fd, fresh_str = tempfile.mkstemp(
                                                    prefix=f"{target.name}.pid{pid}.", suffix=".part", dir=folder
                                                )
                                                fresh_path = Path(fresh_str)
                                                fresh_digest = hashlib.sha256()
                                                fresh_state = _StreamState(0)
                                                fresh_err: httpx.HTTPError | None = None
                                                try:
                                                    try:
                                                        with os.fdopen(fd, "wb") as f:
                                                            _write_stream_chunks(
                                                                f,
                                                                resp,
                                                                state=fresh_state,
                                                                max_end=size,
                                                                digest=fresh_digest,
                                                                done=done,
                                                                total=total,
                                                                report_progress=report_progress,
                                                            )
                                                    except httpx.HTTPError as exc:
                                                        fresh_err = exc
                                                    fresh_got = fresh_state.offset
                                                    if fresh_state.overflowed:
                                                        integrity_failures += 1
                                                        last_error = ("integrity", None)
                                                        break
                                                    if fresh_err is not None:
                                                        if fresh_got > offset:
                                                            _replace_file(fresh_path, active)
                                                            offset = fresh_got
                                                            current_offset = offset
                                                            digest = fresh_digest
                                                            resumed_from_prior = False
                                                        transport_errors.append(fresh_err)
                                                        last_error = ("transport", fresh_err)
                                                        break
                                                    if fresh_got == size:
                                                        if fresh_digest.hexdigest() == sha:
                                                            _replace_file(fresh_path, target)
                                                            delete_active = True
                                                            _cleanup_resumes_for_file(folder, name, sha, keep=active)
                                                            report_progress((done + size) / total, allow_complete=True)
                                                            ok = True
                                                            break
                                                        integrity_failures += 1
                                                        last_error = ("integrity", None)
                                                        break
                                                    # Truncated 200 OK: keep whichever partial file progressed further.
                                                    if fresh_got > offset:
                                                        _replace_file(fresh_path, active)
                                                        offset = fresh_got
                                                        current_offset = offset
                                                        digest = fresh_digest
                                                        resumed_from_prior = False
                                                    incomplete_transfers += 1
                                                    last_error = ("incomplete", None)
                                                    break
                                                finally:
                                                    fresh_path.unlink(missing_ok=True)
                                        else:
                                            # Unexpected 2xx (e.g. 204 No Content, or 206 when no Range was sent).
                                            integrity_failures += 1
                                            last_error = ("integrity", None)
                                            break
                                except httpx.HTTPStatusError as exc:
                                    code = exc.response.status_code
                                    status_codes.append(code)
                                    last_error = ("status", code)
                                    break
                                except httpx.HTTPError as exc:
                                    # When _write_stream_chunks raised mid-stream, `state.offset` and `digest`
                                    # were updated in lockstep and `with active.open(...)` flushed to disk.
                                    if offset > req_start_offset and active.is_file():
                                        try:
                                            disk_size = active.stat().st_size
                                        except OSError:
                                            disk_size = 0
                                        if disk_size == offset and continuations < MAX_RESUME_CONTINUATIONS:
                                            continuations += 1
                                            continue
                                    transport_errors.append(exc)
                                    last_error = ("transport", exc)
                                    break

                                if ok:
                                    break
                                if offset == size:
                                    if digest.hexdigest() == sha:
                                        _replace_file(active, target)
                                        _cleanup_resumes_for_file(folder, name, sha)
                                        report_progress((done + size) / total, allow_complete=True)
                                        ok = True
                                        break
                                    # SHA-256 mismatch: discard corrupt partial bytes.
                                    active.unlink(missing_ok=True)
                                    offset = 0
                                    current_offset = 0
                                    digest = hashlib.sha256()
                                    if resumed_from_prior and not clean_restarted:
                                        # Corrupt bytes may have come from a stale `.resume` file or earlier mirror;
                                        # self-heal by retrying this mirror once cleanly from byte 0.
                                        resumed_from_prior = False
                                        clean_restarted = True
                                        continuations = 0
                                        continue
                                    integrity_failures += 1
                                    last_error = ("integrity", None)
                                    break

                            if ok:
                                if idx > 0:
                                    # Keep the reachable mirror first for remaining files in this install.
                                    bases.remove(base)
                                    bases.insert(0, base)
                                break

                        if not ok:
                            _raise_download_error(
                                name,
                                status_codes=status_codes,
                                transport_errors=transport_errors,
                                integrity_failures=integrity_failures,
                                incomplete_transfers=incomplete_transfers,
                                last_error=last_error,
                                has_partial=(done > 0 or offset > 0),
                            )
                finally:
                    _release_resume_file(active, delete=delete_active)
            done += size
    except OSError as exc:
        if exc.errno == errno.ENOSPC:
            note = " Partial progress was saved and will resume next time." if (done > 0 or current_offset > 0) else ""
            raise LocalSpeechError(
                f"Cannot save the speech model: not enough disk space. Free up space and try again.{note}"
            ) from exc
        raise LocalSpeechError(f"Cannot save the speech model: {exc.strerror or exc}") from exc
    finally:
        if http is None:
            client.close()
    return folder


def _stage_verified_file(
    chunks: Iterable[bytes],
    folder: Path,
    name: str,
    size: int,
    sha: str,
    on_progress: Callable[[int], None],
) -> Path:
    """Write `chunks` to a temp .part file in `folder`, verifying exact size and SHA-256.

    Raises LocalSpeechError (and removes the temp file) if size or SHA-256 mismatches.
    Caller owns committing (`_replace_file`) or unlinking the returned `.part` path.
    """
    digest, got = hashlib.sha256(), 0
    fd, temp_path = tempfile.mkstemp(prefix=f"{name}.pid{os.getpid()}.", suffix=".part", dir=folder)
    part = Path(temp_path)
    try:
        with os.fdopen(fd, "wb") as f:
            for chunk in chunks:
                got += len(chunk)
                if got > size:
                    raise LocalSpeechError(f"File {name} is larger than expected ({size} bytes).")
                f.write(chunk)
                digest.update(chunk)
                on_progress(got)
        if got != size:
            raise LocalSpeechError(f"File {name} has unexpected size ({got} bytes, expected {size}).")
        got_sha = digest.hexdigest()
        if got_sha != sha:
            raise LocalSpeechError(f"SHA-256 mismatch for {name} (got {got_sha[:12]}..., expected {sha[:12]}...).")
        return part
    except BaseException:
        part.unlink(missing_ok=True)
        raise


def _find_dir_source(src: Path, model_folder: str, name: str, remote: str) -> Path | None:
    remote_name = Path(remote).name
    candidates = [
        src / name,
        src / remote,
        src / remote_name,
        src / model_folder / name,
        src / model_folder / remote,
        src / model_folder / remote_name,
    ]
    seen: set[Path] = set()
    for p in candidates:
        if p in seen:
            continue
        seen.add(p)
        if p.is_file():
            return p
    return None


def _normalize_zip_name(raw: str) -> str | None:
    norm = raw.replace("\\", "/").lstrip("/")
    while norm.startswith("./"):
        norm = norm[2:]
    if not norm or norm.endswith("/"):
        return None
    parts = norm.split("/")
    if any(p in ("", ".", "..") for p in parts):
        return None
    return "/".join(parts)


def _find_zip_member(
    members: dict[str, zipfile.ZipInfo],
    top_prefix: str | None,
    model_folder: str,
    name: str,
    remote: str,
) -> zipfile.ZipInfo | None:
    remote_name = Path(remote).name
    rel_candidates = [
        name,
        remote,
        remote_name,
        f"{model_folder}/{name}",
        f"{model_folder}/{remote}",
        f"{model_folder}/{remote_name}",
    ]
    if top_prefix:
        rel_candidates.extend(f"{top_prefix}/{c}" for c in list(rel_candidates))
    for key in rel_candidates:
        if key in members:
            return members[key]
    return None


def import_model(
    spec: str,
    source: Path | str,
    progress: Callable[[float], None] = lambda _: None,
) -> Path:
    """Import a speech model from a local folder or .zip archive with strict SHA-256 verification.

    Verifies every required file's size and SHA-256 into temporary `.part` files before
    atomically replacing any destination file, so a failed or partial import never corrupts
    the model directory.
    """
    key = canonical_spec(spec)
    if key not in MODELS:
        raise LocalSpeechError(f"Unknown speech model: {spec}")
    model = MODELS[key]
    src = Path(source).expanduser()
    if not src.exists():
        raise LocalSpeechError("The selected path does not exist.")
    folder = model_dir(key)
    try:
        folder.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise LocalSpeechError(f"Cannot create the speech model folder: {exc.strerror or exc}") from exc
    _cleanup_stale_parts(folder)

    total = sum(size for _, size, _ in model.files.values())
    done = 0
    staged: list[tuple[Path, Path]] = []
    try:
        if src.is_dir():
            resolved: dict[str, Path] = {}
            missing: list[str] = []
            for name, (remote, _, _) in model.files.items():
                found = _find_dir_source(src, model.folder, name, remote)
                if found is None:
                    missing.append(name)
                else:
                    resolved[name] = found
            if missing:
                raise LocalSpeechError(f"Missing required model file(s): {', '.join(missing)}")
            for name, (_, size, sha) in model.files.items():
                path = resolved[name]
                actual_size = path.stat().st_size
                if actual_size != size:
                    raise LocalSpeechError(f"File {name} has unexpected size ({actual_size} bytes, expected {size}).")

                def read_file(p: Path = path) -> Iterable[bytes]:
                    with p.open("rb") as f:
                        while chunk := f.read(CHUNK):
                            yield chunk

                part = _stage_verified_file(
                    read_file(),
                    folder,
                    name,
                    size,
                    sha,
                    lambda got, d=done: progress(min(1.0, (d + got) / total)),
                )
                staged.append((part, folder / name))
                done += size
        elif src.is_file() and zipfile.is_zipfile(src):
            try:
                zf_cm = zipfile.ZipFile(src, "r")
            except zipfile.BadZipFile as exc:
                raise LocalSpeechError("The selected archive is not a valid .zip file.") from exc
            with zf_cm as zf:
                members: dict[str, zipfile.ZipInfo] = {}
                top_dirs: set[str] = set()
                for info in zf.infolist():
                    if info.is_dir():
                        continue
                    # Ignore Unix symlinks inside archives so they can never impersonate weight files.
                    if ((info.external_attr >> 16) & 0o170000) == 0o120000:
                        continue
                    norm = _normalize_zip_name(info.filename)
                    if norm is None:
                        continue
                    members.setdefault(norm, info)
                    if "/" in norm:
                        top_dirs.add(norm.split("/", 1)[0])
                    else:
                        top_dirs.add("")
                top_prefix = next(iter(top_dirs)) if len(top_dirs) == 1 and "" not in top_dirs else None
                matched: dict[str, zipfile.ZipInfo] = {}
                missing = []
                for name, (remote, _, _) in model.files.items():
                    info = _find_zip_member(members, top_prefix, model.folder, name, remote)
                    if info is None:
                        missing.append(name)
                    else:
                        matched[name] = info
                if missing:
                    raise LocalSpeechError(f"Missing required model file(s): {', '.join(missing)}")
                for name, (_, size, sha) in model.files.items():
                    info = matched[name]
                    if info.file_size > size:
                        raise LocalSpeechError(f"File {name} is larger than expected ({size} bytes).")
                    if info.file_size != size:
                        raise LocalSpeechError(
                            f"File {name} has unexpected size ({info.file_size} bytes, expected {size})."
                        )

                    def read_zip(member: zipfile.ZipInfo = info) -> Iterable[bytes]:
                        try:
                            with zf.open(member, "r") as f:
                                while chunk := f.read(CHUNK):
                                    yield chunk
                        except (zipfile.BadZipFile, RuntimeError, zlib.error) as exc:
                            raise LocalSpeechError("The selected .zip archive is unreadable or encrypted.") from exc

                    part = _stage_verified_file(
                        read_zip(),
                        folder,
                        name,
                        size,
                        sha,
                        lambda got, d=done: progress(min(1.0, (d + got) / total)),
                    )
                    staged.append((part, folder / name))
                    done += size
        else:
            raise LocalSpeechError("Select a folder containing the model files or a .zip archive.")

        for part, target in staged:
            _replace_file(part, target)
        # Clean up any leftover `.resume` files once a local import succeeds.
        for name, (_, _, sha) in model.files.items():
            _cleanup_resumes_for_file(folder, name, sha)
    except OSError as exc:
        for part, _ in staged:
            part.unlink(missing_ok=True)
        raise LocalSpeechError(f"Cannot import the speech model: {exc.strerror or exc}") from exc
    except BaseException:
        for part, _ in staged:
            part.unlink(missing_ok=True)
        raise
    return folder


def remove(spec: str) -> None:
    folder = model_dir(canonical_spec(spec))
    for attempt in range(5):
        try:
            shutil.rmtree(folder)
            return
        except FileNotFoundError:
            if not folder.exists():
                return
            raise LocalSpeechError("Cannot remove the speech model: file not found") from None
        except PermissionError as exc:
            if getattr(exc, "winerror", None) in (5, 32) and attempt < 4:
                time.sleep(0.05 * (attempt + 1))
                continue
            raise LocalSpeechError(f"Cannot remove the speech model: {exc.strerror or exc}") from exc
        except OSError as exc:
            raise LocalSpeechError(f"Cannot remove the speech model: {exc.strerror or exc}") from exc


def _replace_file(part: Path, target: Path) -> None:
    """Atomically move `part` into place, retrying briefly on Windows file-lock errors."""
    for attempt in range(5):
        try:
            part.replace(target)
            return
        except PermissionError as exc:
            if getattr(exc, "winerror", None) not in (5, 32) or attempt == 4:
                raise
            time.sleep(0.05 * (attempt + 1))


# Windows CRT locale names returned by `locale.getlocale()` (e.g. "Chinese (Simplified)_China").
_WIN_LOCALE_LANG = {
    "english": "en",
    "chinese": "zh",
    "german": "de",
    "french": "fr",
    "spanish": "es",
    "japanese": "ja",
    "korean": "ko",
    "portuguese": "pt",
    "russian": "ru",
    "italian": "it",
    "arabic": "ar",
    "hindi": "hi",
    "dutch": "nl",
    "polish": "pl",
    "swedish": "sv",
    "turkish": "tr",
}


def language(supported: tuple[str, ...]) -> str:
    """The user's first preferred language the model knows, else its first."""
    wanted = [os.environ.get("FREEFALL_SPEECH_LANGUAGE", "")]
    if sys.platform == "darwin":
        try:
            from Foundation import NSLocale

            wanted += list(NSLocale.preferredLanguages())
        except ImportError:
            pass
    wanted.append(os.environ.get("LANG", ""))
    try:
        loc = locale.getlocale()[0]
        if loc:
            wanted.append(loc)
    except ValueError:
        pass
    for tag in wanted:
        head = tag.replace("_", "-").split("-")[0].strip().lower()
        base = head.split("(", 1)[0].strip()
        code = _WIN_LOCALE_LANG.get(base, head)
        if code in supported:
            return code
    return supported[0]


def _write_pcm_wav(path: Path, pcm: bytes, rate: int) -> AudioReport:
    even = pcm[: len(pcm) // 2 * 2]
    audio_16k, report = preprocess_for_asr(even, rate, RATE)
    if not audio_16k and even:
        audio_16k = resample(even, rate, RATE) if rate != RATE else even
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(RATE)
        wf.writeframes(audio_16k)
    return report


_SECRET_ENV_EXACT = frozenset(
    {
        "FREEFALL_OWNER_TOKEN",
        "FREEFALL_APP_KEYS",
        "FREEFALL_STT_API_KEY",
        "FREEFALL_LIVE_API_KEY",
        "CUSTOM_OPENAPI_KEY",
        "HF_TOKEN",
        "HUGGING_FACE_HUB_TOKEN",
    }
)


def sanitized_subprocess_env() -> dict[str, str]:
    """Copy os.environ for local speech helpers with API keys and auth tokens scrubbed."""
    app_keys = {k.strip() for k in os.environ.get("FREEFALL_APP_KEYS", "").split(",") if k.strip()}
    out: dict[str, str] = {}
    for k, v in os.environ.items():
        ku = k.upper()
        if k in app_keys or ku in _SECRET_ENV_EXACT or ku.endswith(("_API_KEY", "_SECRET_KEY", "_ACCESS_TOKEN")):
            continue
        out[k] = v
    out["PYTHONUTF8"] = "1"
    return out


class Qwen3ASRModelRunner:
    """Runs a verified local Qwen3-ASR model via the isolated worker process.

    Drains worker stderr on a background daemon thread into a bounded ring so
    noisy torch/transformers logs can never fill the OS pipe buffer and deadlock,
    and reads stdout responses through a queue with explicit timeouts.
    """

    LOAD_TIMEOUT_S = 120.0
    TRANSCRIBE_TIMEOUT_S = 60.0

    def __init__(self, spec: str):
        self.spec = canonical_spec(spec)
        self._python = find_qwen_asr_python()
        if not self._python:
            raise LocalSpeechError(NO_QWEN_ASR_RUNTIME)
        self._proc: subprocess.Popen[str] | None = None
        self._stdout_q: queue.Queue[str | None] = queue.Queue()
        self._stderr_tail: deque[str] = deque(maxlen=40)
        self.device: str = "unknown"
        self.gpu_name: str = ""
        self.dtype: str = ""
        self.attn: str = ""
        self.load_ms: float = 0.0
        self.warmup_ms: float = 0.0
        self.vram_allocated_mb: float = 0.0
        self.vram_reserved_mb: float = 0.0
        self.fallback_reason: str = ""
        self.cuda_devices: list[str] = []
        self._start_and_load()

    @property
    def is_cuda(self) -> bool:
        return self.device.startswith("cuda")

    def _worker_script(self) -> Path:
        return Path(__file__).with_name("qwen_asr_worker.py")

    def _start_and_load(self) -> None:
        self.close()
        self._stdout_q = queue.Queue()
        self._stderr_tail = deque(maxlen=40)
        env = sanitized_subprocess_env()
        env["HF_HUB_OFFLINE"] = "1"
        env["TRANSFORMERS_OFFLINE"] = "1"
        kwargs: dict[str, object] = {
            "stdin": subprocess.PIPE,
            "stdout": subprocess.PIPE,
            "stderr": subprocess.PIPE,
            "text": True,
            "encoding": "utf-8",
            "errors": "replace",
            "bufsize": 1,
            "env": env,
        }
        if sys.platform == "win32":
            kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        try:
            self._proc = subprocess.Popen(
                [self._python, "-u", "-X", "utf8", str(self._worker_script())],
                **kwargs,
            )
        except OSError as exc:
            raise LocalSpeechError(f"Cannot start Qwen3-ASR worker: {exc.strerror or exc}") from exc
        out_stream = self._proc.stdout
        err_stream = self._proc.stderr
        out_q = self._stdout_q
        err_tail = self._stderr_tail

        def _pump_stdout() -> None:
            try:
                if out_stream is not None:
                    for line in out_stream:
                        out_q.put(line)
            except OSError:
                pass
            finally:
                out_q.put(None)

        def _drain_stderr() -> None:
            try:
                if err_stream is not None:
                    for line in err_stream:
                        text = line.strip()
                        if text:
                            err_tail.append(text)
                            if text.startswith("qwen_asr_worker:"):
                                print(f"local_speech: {text[:400]}", file=sys.stderr, flush=True)
            except OSError:
                pass

        threading.Thread(target=_pump_stdout, name="qwen-asr-out", daemon=True).start()
        threading.Thread(target=_drain_stderr, name="qwen-asr-err", daemon=True).start()
        t0 = time.perf_counter()
        resp = self._request({"cmd": "load", "model_dir": str(model_dir(self.spec))}, timeout_s=self.LOAD_TIMEOUT_S)
        if not resp.get("ok"):
            self.close()
            raise LocalSpeechError(f"Cannot load {self.spec}: {resp.get('error', 'unknown error')}")
        wall_ms = (time.perf_counter() - t0) * 1000.0
        self.device = str(resp.get("device") or "unknown")
        self.gpu_name = str(resp.get("gpu_name") or "")
        self.dtype = str(resp.get("dtype") or "")
        self.attn = str(resp.get("attn") or "")
        self.load_ms = float(resp.get("load_ms") or wall_ms)
        self.warmup_ms = float(resp.get("warmup_ms") or 0.0)
        self.vram_allocated_mb = float(resp.get("vram_allocated_mb") or 0.0)
        self.vram_reserved_mb = float(resp.get("vram_reserved_mb") or 0.0)
        self.fallback_reason = str(resp.get("fallback_reason") or "")
        raw_devs = resp.get("cuda_devices")
        self.cuda_devices = [str(d) for d in raw_devs] if isinstance(raw_devs, list) else []
        torch_ver = str(resp.get("torch_version") or "")
        cuda_ver = str(resp.get("cuda_version") or "")
        cuda_avail = resp.get("cuda_available")
        if self.cuda_devices:
            print(
                f"local_speech: detected CUDA GPU(s): {'; '.join(self.cuda_devices)}",
                file=sys.stderr,
                flush=True,
            )
        if self.is_cuda:
            gpu_part = f"{self.gpu_name}, " if self.gpu_name else ""
            print(
                f"local_speech: {self.spec} ready on {self.device} ({gpu_part}dtype={self.dtype}, "
                f"attn={self.attn}, vram={self.vram_allocated_mb:.0f}/{self.vram_reserved_mb:.0f} MiB, "
                f"load={self.load_ms:.0f} ms, warmup={self.warmup_ms:.0f} ms, torch={torch_ver}, cuda={cuda_ver})",
                file=sys.stderr,
                flush=True,
            )
        else:
            reason_part = f", reason={self.fallback_reason}" if self.fallback_reason else ""
            print(
                f"local_speech: WARNING {self.spec} running on {self.device} "
                f"(dtype={self.dtype or 'unknown'}, load={self.load_ms:.0f} ms, "
                f"cuda_available={cuda_avail}, torch={torch_ver}, cuda={cuda_ver}{reason_part})",
                file=sys.stderr,
                flush=True,
            )

    def _stderr_summary(self) -> str:
        if not self._stderr_tail:
            return ""
        return " | ".join(list(self._stderr_tail)[-4:])[-300:]

    def _request(self, payload: dict[str, object], *, timeout_s: float) -> dict[str, object]:
        proc = self._proc
        if proc is None or proc.poll() is not None or proc.stdin is None:
            raise LocalSpeechError(f"Qwen3-ASR worker for {self.spec} is not running.")
        try:
            proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
            proc.stdin.flush()
        except OSError as exc:
            self.close()
            raise LocalSpeechError(f"Qwen3-ASR worker communication failed: {exc.strerror or exc}") from exc
        try:
            line = self._stdout_q.get(timeout=timeout_s)
        except queue.Empty:
            self.close()
            raise LocalSpeechError(f"Qwen3-ASR worker timed out after {int(timeout_s)}s.") from None
        if line is None:
            detail = self._stderr_summary()
            self.close()
            suffix = f": {detail}" if detail else ""
            raise LocalSpeechError(f"Qwen3-ASR worker exited unexpectedly{suffix}")
        try:
            data = json.loads(line)
        except ValueError as exc:
            self.close()
            raise LocalSpeechError(f"Invalid response from Qwen3-ASR worker: {exc}") from exc
        return data if isinstance(data, dict) else {"ok": False, "error": "unexpected worker reply"}

    def transcribe(self, pcm: bytes, rate: int, language_hint: str = "", context: str = "") -> str:
        even = pcm[: len(pcm) // 2 * 2]
        if rate <= 0 or len(even) < max(2, rate * 2 // 10):
            return ""
        if self._proc is None or self._proc.poll() is not None:
            self._start_and_load()
        lang_name = _QWEN_ASR_LANGUAGE.get(_primary_language_code(language_hint), "")
        ctx = context.strip()[:_QWEN_ASR_CONTEXT_MAX_CHARS]
        audio_s = len(even) / (rate * 2)
        fd, temp_path = tempfile.mkstemp(prefix="freefall-qwen3-asr-", suffix=".wav")
        os.close(fd)
        wav_path = Path(temp_path)
        t0 = time.perf_counter()
        try:
            report = _write_pcm_wav(wav_path, even, rate)
            trimmed_s = report.out_s if report.out_s > 0 else audio_s
            use_ctx = (
                ctx
                if (
                    ctx
                    and report.speech_rms_db >= _QWEN_ASR_CONTEXT_MIN_SPEECH_DBFS
                    and report.voiced_ratio >= _QWEN_ASR_CONTEXT_MIN_VOICED_RATIO
                )
                else ""
            )
            # Bound max_new_tokens proportionally to trimmed audio length (leaving room
            # for Qwen3-ASR's ~5-token language header) so quiet/noisy clips cannot
            # stall GPU decoding for 5+ seconds generating 130+ junk tokens.
            max_tokens = max(32, min(256, int(trimmed_s * 20) + 20))
            req: dict[str, object] = {
                "cmd": "transcribe",
                "wav_path": str(wav_path),
                "language": lang_name,
                "max_new_tokens": max_tokens,
            }
            if use_ctx:
                req["context"] = use_ctx
            resp = self._request(req, timeout_s=self.TRANSCRIBE_TIMEOUT_S)
        finally:
            wav_path.unlink(missing_ok=True)
        if not resp.get("ok"):
            if resp.get("fatal"):
                self.close()
            from ..redact import redact

            raw_err = " ".join(redact(str(resp.get("error") or "unknown error")).split())[:240]
            raise LocalSpeechError(f"Qwen3-ASR transcription failed: {raw_err}")
        text = str(resp.get("text") or "").strip()
        dropped_echo = False
        if text and is_qwen_context_echo(text, use_ctx, audio_s=trimmed_s, speech_dbfs=report.speech_rms_db):
            text = ""
            dropped_echo = True
        wall_ms = (time.perf_counter() - t0) * 1000.0
        worker_ms = float(resp.get("transcribe_ms") or wall_ms)
        dev = str(resp.get("device") or self.device)
        rtf = (worker_ms / 1000.0 / audio_s) if audio_s > 0 else 0.0
        echo_tag = " dropped=context_echo" if dropped_echo else ""
        print(
            f"local_speech: {self.spec} transcribed {audio_s:.2f}s audio in {worker_ms:.0f} ms "
            f"(wall={wall_ms:.0f} ms, device={dev}, lang={lang_name or 'auto'}, ctx={len(use_ctx)}, "
            f"max_tok={max_tokens}, rtf={rtf:.2f}, chars={len(text)}{echo_tag}; {report.format_diag()})",
            file=sys.stderr,
            flush=True,
        )
        return text

    def close(self) -> None:
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        try:
            if proc.poll() is None:
                if proc.stdin is not None:
                    try:
                        proc.stdin.write('{"cmd": "quit"}\n')
                        proc.stdin.flush()
                    except OSError:
                        pass
                    try:
                        proc.stdin.close()
                    except OSError:
                        pass
                try:
                    proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    try:
                        proc.wait(timeout=2.0)
                    except subprocess.TimeoutExpired:
                        pass
        except Exception:
            try:
                proc.kill()
            except OSError:
                pass
        finally:
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except OSError:
                        pass


class Model:
    def __init__(self, spec: str):
        import numpy as np
        import onnx_asr
        import onnxruntime as ort

        key = canonical_spec(spec)
        m = MODELS[key]
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = min(THREADS, os.cpu_count() or 1)
        opts.log_severity_level = 3
        self.np, self.spec = np, key
        self.options = {"language": language(m.languages)} if m.languages else {}
        t0 = time.perf_counter()
        try:
            self.asr = onnx_asr.load_model(
                m.kind,
                str(model_dir(key)),
                quantization=m.variant,
                sess_options=opts,
                providers=["CPUExecutionProvider"],
            )
        except LocalSpeechError:
            raise
        except Exception as exc:
            print(f"local_speech: failed to load {key}: {type(exc).__name__}: {exc}", file=sys.stderr, flush=True)
            raise LocalSpeechError(
                f"Could not load speech model {key}. Re-download or re-import it in Settings > Voice."
            ) from exc
        load_ms = (time.perf_counter() - t0) * 1000.0
        print(
            f"local_speech: {key} ready on cpu (ONNX CPUExecutionProvider, threads={opts.intra_op_num_threads}, load={load_ms:.0f} ms)",
            file=sys.stderr,
            flush=True,
        )

    def transcribe(self, pcm: bytes, rate: int, language_hint: str = "", context: str = "") -> str:
        _ = context
        np = self.np
        even = pcm[: len(pcm) // 2 * 2]
        if rate <= 0 or len(even) < max(2, rate * 2 // 10):
            return ""
        audio_16k, report = preprocess_for_asr(even, rate, RATE)
        if not audio_16k:
            return ""
        wave = np.frombuffer(audio_16k, np.int16).astype(np.float32) / 32768
        if len(wave) < RATE // 10:
            return ""
        # The loaded model is shared. Override its default only for this utterance.
        options = {"language": language_hint} if language_hint in MODELS[self.spec].languages else self.options
        audio_s = len(wave) / RATE
        t0 = time.perf_counter()
        try:
            text = str(self.asr.recognize(wave, sample_rate=RATE, **options)).strip()
        except LocalSpeechError:
            raise
        except Exception as exc:
            print(
                f"local_speech: recognize failed for {self.spec}: {type(exc).__name__}: {exc}",
                file=sys.stderr,
                flush=True,
            )
            raise LocalSpeechError(f"On-device speech model {self.spec} failed. Try again or switch models.") from exc
        ms = (time.perf_counter() - t0) * 1000.0
        rtf = (ms / 1000.0 / audio_s) if audio_s > 0 else 0.0
        print(
            f"local_speech: {self.spec} transcribed {audio_s:.2f}s audio in {ms:.0f} ms "
            f"(device=cpu, rtf={rtf:.2f}, chars={len(text)}; {report.format_diag()})",
            file=sys.stderr,
            flush=True,
        )
        return text

    def close(self) -> None:
        self.asr = None


_model: Model | Qwen3ASRModelRunner | None = None
_loaded_files: _FileState | None = None
_lock = threading.Lock()  # one load, and one utterance at a time


def qwen_asr_on_cuda(spec: str) -> bool:
    """True when ``spec`` is currently loaded in a live Qwen3-ASR worker on CUDA."""
    key = canonical_spec(spec)
    if not is_qwen_asr(key):
        return False
    loaded = _model
    return isinstance(loaded, Qwen3ASRModelRunner) and loaded.spec == key and loaded.is_cuda


def _unload_locked() -> None:
    global _model, _loaded_files
    loaded, _model = _model, None
    _loaded_files = None
    if loaded is not None:
        try:
            loaded.close()
        except Exception:
            pass


def unload() -> None:
    """Release the loaded local speech model and stop any worker process cleanly."""
    acquired = _lock.acquire(timeout=2.0)
    try:
        _unload_locked()
    finally:
        if acquired:
            _lock.release()


atexit.register(unload)


def _check_loaded_files(spec: str) -> None:
    # An installer in another process can replace or delete files while loaded (#3475).
    if _file_state(spec) != _loaded_files:
        _unload_locked()
        raise LocalSpeechError("Speech model changed. Try again.")


def _run(spec: str, pcm: bytes | None, rate: int = RATE, language_hint: str = "", context: str = "") -> str:
    global _model, _loaded_files
    key = canonical_spec(spec)
    with _lock:
        state = _file_state(key)
        if _model is not None and _model.spec == key and state != _loaded_files:
            _unload_locked()
        if _model is None or _model.spec != key:
            if why := problem(key):
                raise LocalSpeechError(why)
            if state is None:
                raise LocalSpeechError("Speech model changed. Try again.")
            _unload_locked()  # free the other one first
            _model = Qwen3ASRModelRunner(key) if is_qwen_asr(key) else Model(key)
            _loaded_files = state
            _check_loaded_files(key)
        if pcm is None:
            return ""
        if is_qwen_asr(key):
            text = _model.transcribe(pcm, rate, language_hint, context=context)
        else:
            text = _model.transcribe(pcm, rate, language_hint)
        _check_loaded_files(key)
        return text


def preload(spec: str, *, on_problem: Callable[[str], None] | None = None) -> None:
    """Load the model in the background, so startup and the first request do not wait (#2533)."""
    key = canonical_spec(spec)

    def load() -> None:
        if why := problem(key):
            if on_problem is not None:
                on_problem(why)
            return
        try:
            _run(key, None)
        except LocalSpeechError as exc:
            if on_problem is not None:
                on_problem(str(exc))
            else:
                print(f"local_speech: preload failed for {key}: {exc}", file=sys.stderr, flush=True)
        except Exception as exc:
            msg = f"Could not preload speech model {key} ({type(exc).__name__})."
            if on_problem is not None:
                on_problem(msg)
            else:
                print(f"local_speech: {msg}: {exc}", file=sys.stderr, flush=True)

    threading.Thread(target=load, name="speech-model", daemon=True).start()


class LocalTranscription:
    def __init__(self, spec: str, language_hint: str = "", data_dir: str | Path | None = None):
        self.name = canonical_spec(spec)
        self.language_hint = language_hint
        self.data_dir = data_dir
        self.last_ms = 0.0

    async def warm(self) -> None:
        """Load the model now (seconds), so the first request does not wait."""
        await asyncio.to_thread(_run, self.name, None)

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        t0 = time.perf_counter()
        ctx = qwen_asr_context(self.language_hint, self.data_dir) if is_qwen_asr(self.name) else ""
        text = await asyncio.to_thread(_run, self.name, pcm, rate, self.language_hint, ctx)
        self.last_ms = (time.perf_counter() - t0) * 1000
        return text
