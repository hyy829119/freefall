"""Typed configuration from TOML + environment + CLI overrides.

Lookup order (later wins): defaults, ~/.config/freefall/config.toml,
./freefall.toml, environment (FREEFALL_*), CLI flags. The
working-directory file may not set keys, endpoints or safety settings
(CWD_CONFIG_UNTRUSTED).

API keys are never stored in config. Config only names the environment
variable that holds each key, so `secret-run exec --use NAME` style injection
works without the key touching disk.
"""

from __future__ import annotations

import ipaddress
import math
import os
import re
import sys
import tomllib
from dataclasses import dataclass, field, fields
from pathlib import Path
from typing import Any, Literal
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit

ARK_SEED = "ark:doubao-seed-2-2-turbo-261215"

# vendor -> env var names tried in order
DEFAULT_KEY_ENVS: dict[str, list[str]] = {
    "openai": ["OPENAI_API_KEY"],
    "groq": ["GROQ_API_KEY"],
    "anthropic": ["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"],
    "gemini": ["GEMINI_API_KEY", "GOOGLE_API_KEY"],
    "openrouter": ["OPENROUTER_API_KEY"],
    "ark": ["ARK_API_KEY"],
    "deepseek": ["DEEPSEEK_API_KEY"],
    "vercel": ["AI_GATEWAY_API_KEY"],
    "openai-compatible": ["CUSTOM_OPENAPI_KEY", "OPENAI_COMPATIBLE_API_KEY"],
    "custom-realtime": ["FREEFALL_LIVE_API_KEY", "CUSTOM_OPENAPI_KEY", "OPENAI_COMPATIBLE_API_KEY"],
    "deepgram": ["DEEPGRAM_API_KEY"],
    "typesafe": ["TYPESAFE_API_KEY"],
    "dashscope": ["DASHSCOPE_API_KEY"],
    "doubao": ["ARK_API_KEY"],
    # Bearer key of a dexter-server started with DEXTER_SERVER_KEY (optional).
    "dexter": ["FREEFALL_DEXTER_KEY"],
}

DEFAULT_BASE_URLS: dict[str, str] = {
    "openai": "https://api.openai.com/v1",
    "groq": "https://api.groq.com/openai/v1",
    "anthropic": "https://api.anthropic.com/v1",
    "gemini": "https://generativelanguage.googleapis.com/v1beta",
    "openrouter": "https://openrouter.ai/api/v1",
    "ark": "https://ark.cn-beijing.volces.com/api/v3",
    "deepseek": "https://api.deepseek.com",
    "qwen": "https://dashscope.aliyuncs.com/compatible-mode/v1",
    "doubao": "https://ark.cn-beijing.volces.com/api/v3",
    "vercel": "https://ai-gateway.vercel.sh/v1",
    "ollama": "http://localhost:11434/v1",
    "lmstudio": "http://localhost:1234/v1",
    "vllm": "http://localhost:8000/v1",
    "openai-compatible": "http://localhost:8000/v1",
    # Local Whisper server for speech-to-text (README: Voice that stays on your Mac). Loopback only:
    # audio/stt.py refuses any other host.
    "whisper-local": "http://127.0.0.1:8178/v1",
    # Generic loopback typed-decision servers (decide/http_decider.py):
    # Laya's Jev-shaped /v1/systemone server is the motivating example.
    "http": "http://127.0.0.1:8199/v1",
}

FREEFALL_ENVS = {
    "FREEFALL_ESCALATE_MODEL": "escalate_model",
    "FREEFALL_PLANNER_TOOLS": "planner_tools",
    "FREEFALL_POINTER": "pointer",
    "FREEFALL_DEXTER_URL": "dexter_url",
    "FREEFALL_POINTER_GUARD_BOX": "pointer_guard_box",
    "FREEFALL_DEXTER_ALLOW_CLEARTEXT": "dexter_allow_cleartext",
    "FREEFALL_POINTER_SPACE": "pointer_grounding_space",
    "FREEFALL_POINTER_REFINE": "pointer_grounding_refine",
}

# Every %NAME% in a path, overlapping (in "5%%TEMP%" the second % starts one),
# for the cmd-style references Windows writes (%LOCALAPPDATA%,
# %ProgramFiles(x86)%). Nothing in a Path or in Python expands them (#1969).
WINDOWS_VARIABLE = re.compile(r"(?=(%([^%=\s]+)%))")
CWD_CONFIG = Path("freefall.toml")
CONFIG_PATHS = [
    Path.home() / ".config" / "freefall" / "config.toml",
    CWD_CONFIG,
]
# A config file in the working directory can ride along with a cloned repo.
# It may not reroute API traffic, screen frames or voice (provider, stt,
# live_provider, grounder, decider), pick which env vars are
# read as keys, weaken the safety check, or choose a program to run (codex_bin).
# The user config and an explicit --config path keep full trust; environment
# variables still apply.
CWD_CONFIG_UNTRUSTED = frozenset(
    {
        "base_urls",
        "keys",
        "key_envs",
        "decider",
        # Which other providers and deciders an MCP caller or a client may
        # pick (safety/egress.py).
        "allowed_providers",
        "allowed_deciders",
        "risk_check",
        "risk_threshold",
        "risk_timeout_s",
        "risk_fast_path",
        "confirmations",
        "drive_allowed",
        "pointer",
        "dexter_url",
        "dexter_allow_cleartext",
        "pointer_grounding_space",
        "pointer_grounding_refine",
        "codex_bin",
        # Where the screen and the voice go: a cloned repo must not pick
        # another company than the one the user chose.
        "provider",
        "escalate_model",
        "stt",
        "stt_base_url",
        "stt_early",
        # Live can send voice clips or continuous audio and screen frames
        # to live_provider, and screen crops to the grounder.
        "live_provider",
        "live_base_url",
        "grounder",
        # Session logs and run records: a cloned repo must not turn logging on
        # or point it into a folder it controls, where it could be committed.
        "data_dir",
        "runs_dir",
        "log_sessions",
        # Which display is captured, and the frame guard's allowed box.
        "display",
        "pointer_guard_box",
        # Per-app notes go into the planner prompt: a user who turned them off
        # keeps them off whatever a cloned repo says.
        "app_notes",
        # Sent as-is to OpenAI-compatible servers: on a paid endpoint a higher
        # effort bills more reasoning tokens, so a cloned repo may not raise it.
        "reasoning_effort",
        "adaptive_reasoning",
        "reasoning_effort_high",
        "ocr_assist",
        "turn_history",
        "compare_prev_frame",
        "single_frame_crosshair",
        "state_diff",
        "post_reflect",
        "reflect_effort",
        "reflect_max_tokens",
        "fast_burst_max_turns",
        "rolling_memory",
        "memory_max_tokens",
        "reasoning_rescue",
    }
)


def _is_loopback(host: str | None) -> bool:
    if not host:
        return False
    # "[::1]" as written in a URL, "localhost." as a fully qualified name.
    name = host.strip("[]").lower().rstrip(".")
    if name == "localhost":
        return True
    try:
        ip = ipaddress.ip_address(name)
    except ValueError:
        return False  # any other name may resolve off this Mac
    # ::ffff:127.0.0.1 is 127.0.0.1 (Python 3.11's is_loopback says no).
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None:
        ip = ip.ipv4_mapped
    return ip.is_loopback


def realtime_ws_url(base_url: str, model: str) -> str:
    """WebSocket URL for an OpenAI-style realtime endpoint.

    `https` becomes `wss` and `http` becomes `ws`, in any letter case. The
    model is query-encoded, so a slash or space in the id cannot break the URL.
    If `base_url` already ends with `/realtime`, it is not duplicated, and any
    safe existing query parameters (for example `duplex=1` on vLLM-Omni) are
    preserved alongside `model`.
    """
    parts = urlsplit(base_url)
    scheme = {"http": "ws", "https": "wss", "ws": "ws", "wss": "wss"}.get(parts.scheme.lower(), "wss")
    base_path = parts.path.rstrip("/")
    path = base_path if base_path.lower().endswith("/realtime") else f"{base_path}/realtime"
    params = [(k, v) for k, v in parse_qsl(parts.query, keep_blank_values=False) if k.lower() != "model"]
    if model:
        params.append(("model", model))
    return urlunsplit((scheme, parts.netloc, path, urlencode(params), ""))


def qwen_realtime_base_url(base_url: str) -> str:
    """Normalize a Qwen/DashScope HTTP or WS base URL for Realtime WebSocket use.

    Strips an accidental `/chat/completions` suffix and remaps DashScope's HTTP
    `/compatible-mode/v1` (or empty path) onto `/api-ws/v1` while preserving
    explicit custom WebSocket paths such as `/api-ws/v1/realtime`.
    """
    parts = urlsplit(base_url)
    path = parts.path.rstrip("/")
    if path.lower().endswith("/chat/completions"):
        path = path[: -len("/chat/completions")].rstrip("/")
    if path.lower() in {"", "/compatible-mode/v1"}:
        scheme = {"http": "ws", "https": "wss", "ws": "ws", "wss": "wss"}.get(parts.scheme.lower(), "wss")
        return urlunsplit((scheme, parts.netloc, "/api-ws/v1", "", ""))
    return urlunsplit((parts.scheme, parts.netloc, path, "", ""))


def _normalize_ws_proxy(scheme: str, proxy: str) -> str:
    """Rewrite system proxy spellings websockets rejects into ones it accepts."""
    head, sep, rest = proxy.partition("://")
    if not sep:
        return f"socks5h://{proxy}" if scheme == "socks" and not proxy.startswith("/") else proxy
    proto = head.lower()
    if proto == "socks" or (scheme == "socks" and proto == "http"):
        return f"socks5h://{rest}"
    return proxy


def ws_proxy(url: str) -> str | Literal[True] | None:
    """`proxy=` for websockets' connect: None (direct) for a loopback host, so
    a local server never sends its key and frames through a proxy (as the
    httpx clients and dexter do); otherwise the system proxy, rewriting
    Windows' `socks://` scheme to `socks5h://` (matching macOS SOCKS in
    websockets) and honoring `ALL_PROXY` as a fallback."""
    parts = urlsplit(url)
    host = parts.hostname
    if _is_loopback(host):
        return None
    if not host:
        return True
    secure = parts.scheme.lower() in ("wss", "https")
    try:
        port = parts.port or (443 if secure else 80)
    except ValueError:
        return True

    # Lazy import: config loads at `freefall serve` startup, before any remote
    # WebSocket opens, so avoid importing urllib.request on the cold path.
    import urllib.request

    try:
        bypass_host = host if host.isascii() else host.encode("idna").decode("ascii")
    except UnicodeError:
        bypass_host = host
    if urllib.request.proxy_bypass(f"{bypass_host}:{port}"):
        return True

    proxies = urllib.request.getproxies()
    schemes = ("wss", "socks", "https", "all") if secure else ("ws", "socks", "https", "http", "all")
    skipped_blank = False
    for scheme in schemes:
        raw = proxies.get(scheme)
        if raw is None:
            continue
        proxy = raw.strip()
        if not proxy:
            skipped_blank = True
            continue
        resolved = _normalize_ws_proxy(scheme, proxy)
        websockets_resolved = "socks5h://" + raw[7:] if scheme == "socks" and raw.startswith("http://") else raw
        if scheme != "all" and not skipped_blank and resolved == websockets_resolved:
            return True
        return resolved
    return None if skipped_blank else True


MAX_BASE_URL_CHARS = 512


def check_base_url(vendor: str, url: str, *, allow_ws: bool = False) -> None:
    """Raise ValueError for a provider URL that would leak keys or screenshots.

    Keys and frames go to this URL. Credentials in the URL end up in logs, and
    cleartext http/ws to another host sends both over the network unencrypted.
    The error never echoes the URL, which may hold a credential.
    """
    if len(url) > MAX_BASE_URL_CHARS:
        raise ValueError(f"base URL for {vendor!r} is too long (maximum {MAX_BASE_URL_CHARS} characters)")
    try:
        parts = urlsplit(url)
        host = parts.hostname
        _ = parts.port  # raises on a malformed port
    except ValueError:
        raise ValueError(f"base URL for {vendor!r} is not a valid URL") from None
    if parts.username is not None or parts.password is not None or "@" in parts.netloc:
        raise ValueError(f"base URL for {vendor!r} must not contain credentials")
    allowed = ("http", "https", "ws", "wss") if allow_ws else ("http", "https")
    if parts.scheme not in allowed or not host:
        schemes = "http://, https://, ws:// or wss://" if allow_ws else "http:// or https://"
        raise ValueError(f"base URL for {vendor!r} must be an {schemes} URL")
    cleartext_ok = os.environ.get("FREEFALL_ALLOW_CLEARTEXT_BASE_URL") == "1"
    if parts.scheme in ("http", "ws") and not _is_loopback(host) and not cleartext_ok:
        secure = "wss://" if parts.scheme == "ws" else "https://"
        raise ValueError(
            f"base URL for {vendor!r} uses cleartext {parts.scheme}:// to {host!r}, which would send keys and "
            f"screenshots unencrypted; use {secure}, an SSH tunnel to a local port, or set "
            "FREEFALL_ALLOW_CLEARTEXT_BASE_URL=1"
        )


# Turn limits when the user has not set max_turns. Drive tasks often need
# more than six turns: 4 of 14 real Drive runs stopped at 6 before finishing.
# The repeat detector and Esc twice still stop a run that goes nowhere.
DEFAULT_MAX_TURNS = 6
DRIVE_MAX_TURNS = 10


@dataclass
class Config:
    provider: str = "openrouter:google/gemini-3.1-flash-lite"
    escalate_model: str = ""
    planner_tools: str = "off"
    decider: str = "openai:gpt-6-luna"
    dry_run: bool = True

    # capture
    max_edge: int = 1280
    fps: float = 4.0
    jpeg_quality: int = 70
    change_threshold: float = 1.5  # mean abs diff (0..255) on a small gray thumbnail
    heartbeat_s: float = 2.0  # keep a frame at least this often even if unchanged
    ring_size: int = 8
    display: int = 0  # 0 = display under the cursor, else CGDirectDisplayID index (1-based)
    exclude_bundle_ids: list[str] = field(default_factory=list)

    # brain
    # 0: the mode's default, DRIVE_MAX_TURNS in Drive (and a live terminal
    # run), DEFAULT_MAX_TURNS otherwise. Any other value, from the config
    # file, FREEFALL_MAX_TURNS or --max-turns, is used in every mode.
    max_turns: int = 0
    max_seconds: float = 120.0
    max_tokens: int = 600
    frames_per_turn: int = 1
    # Prior turns kept as lightweight text-only user/assistant chat messages within
    # one task (0 = stateless 2-message prompt; old screenshots are never re-sent).
    turn_history: int = 4
    # Attach the previous turn's pre-action screenshot (Image 1) alongside the current
    # screen (Image 2) when frames_per_turn == 1 and a mutating turn changed the screen.
    compare_prev_frame: bool = True
    # Draw the last click's red crosshair directly onto the single current post-action
    # frame instead of uploading 2 full-resolution images per turn (~45% fewer vision tokens).
    single_frame_crosshair: bool = True
    # Include a compact, privacy-safe structured state diff (frontmost app, windows,
    # tabs/layers/controls, masked-frame OCR text delta, changed region) on turns 2+.
    state_diff: bool = True
    # Same-model System 2 post-action low-thinking reflector & milestone planner:
    # "auto" (live non-guide sessions on real providers), "smart", "always", or "off".
    post_reflect: str = "auto"
    reflect_effort: str = "low"
    reflect_max_tokens: int = 2048
    fast_burst_max_turns: int = 8
    # Append-only KV-cache-friendly rolling context with 90%->50% hysteresis block compaction.
    rolling_memory: bool = True
    memory_max_tokens: int = 32768
    # Automatically rescue command lines / JSON with thinking disabled when a reasoning
    # model exhausts max_tokens inside <think> without emitting final content.
    reasoning_rescue: bool = True
    app_response_timeout_s: float = 1.5
    coordinate_space: str = "auto"  # how the planner writes X Y: auto (per provider) | pixels | norm1000
    # Windows built-in WinRT OCR grounding: supplements sparse UIA element tables
    # on already-captured (password-masked) frames. Ignored off Windows.
    ocr_assist: bool = True

    # safety
    risk_threshold: float = 0.6  # normalized 0..1; at or above needs confirmation
    risk_timeout_s: float = 2.5
    risk_check: str = "mutating"  # "mutating" | "off"
    # First tier of the risk check: `press #N` on, or `type #N` of one plain
    # line into, an ordinary named text field of the accessibility table
    # skips the decider call; pixel lines never do (docs/safety.md layer 4).
    # False: every mutating command waits for the decider.
    risk_fast_path: bool = True
    # Ask before irreversible, high-risk actions (send, delete, pay,
    # credentials). False: never ask; deny rules still apply. Only the app
    # that started this brain can turn it off per session (session.create
    # `confirmations: false`); other clients can only turn it on.
    confirmations: bool = True
    # Providers and deciders an MCP caller (freefall_run_task) or the client's
    # live.start may choose besides `provider`, `decider` and `live_provider`
    # (safety/egress.py). Local ones are always allowed. An entry without a
    # model ("openrouter") allows any model of that vendor.
    allowed_providers: list[str] = field(default_factory=list)
    allowed_deciders: list[str] = field(default_factory=list)
    # Drive mode (real mouse and keyboard) for clients other than the app
    # that started this brain. Off: their drive_consent is ignored. The app
    # that started the brain sets it per session (public #958).
    drive_allowed: bool = False

    # pointer lane: the planner writes `point "Click the Apply button"` and a
    # pointer model does the mouse work. Off unless set. FREEFALL_POINTER and
    # FREEFALL_DEXTER_URL set these from the environment.
    pointer: str = ""  # "" | "dexter" | "dexter:ws://host:port/ws"
    dexter_url: str = ""
    pointer_max_seconds: float = 20.0
    # When the screen does not show the effect, Dexter presses again. Cap it.
    pointer_max_presses: int = 2
    # "x0,y0,x1,y1" in frame pixels (with a target app the frame is the app
    # crop, so these are crop-relative): refuse any frame lit outside this box
    # (privacy.check). For benches and tests against one fixture app.
    pointer_guard_box: str = ""
    # ws:// to a host that is not this Mac is refused unless this is set.
    dexter_allow_cleartext: bool = False
    # Coordinate space for `grounding:*` pointer models ("auto" | "norm1000" | "pixels" | "norm1").
    pointer_grounding_space: str = "auto"
    # Optional two-stage local crop refinement for small targets on high-res displays.
    pointer_grounding_refine: bool = False

    # voice
    stt: str = "openai:gpt-4o-mini-transcribe"  # "whisper-local" keeps the audio on this Mac
    # Optional dedicated base URL for cloud speech-to-text (independent of the
    # main planner's base_urls). Set via user config or FREEFALL_STT_BASE_URL.
    stt_base_url: str = ""
    # Spoken language as an ISO 639-1 code ("es", "fr", "pt-BR" -> "pt"); ""
    # = detect. Sent to the transcription call and named in the planner prompt.
    stt_language: str = ""
    partial_every_s: float = 1.0
    # Start transcribing in the pause before push to talk is released (or the
    # VAD closes an utterance), so the transcript is ready sooner
    # (audio/early.py). "auto": only when speech-to-text stays on this
    # computer; "on": any vendor (a cloud service may be called twice); "off".
    stt_early: str = "auto"

    # live mode (README: Live mode)
    live_provider: str = "gemini-live:gemini-4-live"
    # Optional dedicated base URL for custom OpenAI-compatible Realtime servers
    # (for example vLLM-Omni running MiniCPM-o 4.5 or Qwen3-Omni). Set via user
    # config or FREEFALL_LIVE_BASE_URL; never honored from ./freefall.toml.
    live_base_url: str = ""
    grounder: str = "gemini-computer-use:gemini-3.5-flash-lite"  # "" = AX only
    live_silence_ms: int = 300  # end-of-speech silence before the live model answers

    # ChatGPT plan (provider "chatgpt:"): runs the user's own Codex CLI. Off
    # unless that provider is picked. "" = find a trusted `codex` in the usual
    # install folders, then absolute PATH folders; else an absolute path. Never
    # installed or downloaded by Freefall, and never set by ./freefall.toml.
    codex_bin: str = ""
    codex_effort: str = "low"  # reasoning effort per planner turn; "" = the model's default

    # Ollama: thinking is off by default so thinking models
    # answer with command lines fast. [ollama] think = true keeps it on for
    # every model; think = ["qwen3-vl:8b"] keeps it on for those models only.
    ollama: dict[str, Any] = field(default_factory=dict)
    # OpenAI-compatible servers (openai-compatible, lmstudio, vllm, and
    # ollama with thinking kept on): sent as `reasoning_effort` when set, e.g.
    # "none" to turn thinking off on a server that thinks by default. "" =
    # not sent. OpenRouter, DeepSeek and Vercel never send it.
    reasoning_effort: str = ""
    # Adaptive reasoning (#1461 follow-up): when on, planner turns run at
    # `reasoning_effort` (default "none" when unset) and escalate to
    # `reasoning_effort_high` for turns the deterministic risk words or the
    # previous turn's gate verdict flag. Off (default): unchanged behavior.
    adaptive_reasoning: bool = False
    reasoning_effort_high: str = "medium"

    # storage
    runs_dir: str = "runs"
    log_sessions: bool = False  # serve: write one JSONL timing log per app session to runs_dir
    data_dir: str = str(Path.home() / ".freefall")
    # Per-app notes (data_dir/app-notes.json, `freefall notes`): sent to the
    # model only for the app they are written for. False: never sent. A
    # client can turn them off per session (session.create `app_notes: false`).
    app_notes: bool = True

    key_envs: dict[str, list[str]] = field(default_factory=lambda: {k: list(v) for k, v in DEFAULT_KEY_ENVS.items()})
    base_urls: dict[str, str] = field(default_factory=lambda: dict(DEFAULT_BASE_URLS))
    # Field names set explicitly by config file, env var, or CLI override.
    named: set[str] = field(default_factory=set, init=False, repr=False)

    # ---- secrets (never stored, read from env at call time) ----
    @staticmethod
    def _clean_api_key(name: str, raw: str | None) -> str | None:
        if raw is None:
            return None
        value = raw.strip()
        if not value:
            return None
        if any(ord(c) <= 32 or ord(c) >= 127 for c in value):
            raise ValueError(f"{name} must contain printable ASCII characters only (no spaces)")
        return value

    def api_key(self, vendor: str) -> str | None:
        for name in self.key_envs.get(vendor, []):
            value = self._clean_api_key(name, os.environ.get(name))
            if value is not None:
                return value
        return None

    def stt_api_key(self, vendor: str) -> str | None:
        """Dedicated cloud STT key (`FREEFALL_STT_API_KEY`) when set, else `vendor`'s key."""
        dedicated = self._clean_api_key("FREEFALL_STT_API_KEY", os.environ.get("FREEFALL_STT_API_KEY"))
        return dedicated or self.api_key(vendor)

    def has_stt_base_url_override(self) -> bool:
        return bool((os.environ.get("FREEFALL_STT_BASE_URL") or self.stt_base_url or "").strip())

    def live_api_key(self, vendor: str) -> str | None:
        """Dedicated Live key (`FREEFALL_LIVE_API_KEY`) when set, else `vendor`'s key."""
        dedicated = self._clean_api_key("FREEFALL_LIVE_API_KEY", os.environ.get("FREEFALL_LIVE_API_KEY"))
        return dedicated or self.api_key(vendor)

    def has_live_base_url_override(self) -> bool:
        return bool((os.environ.get("FREEFALL_LIVE_BASE_URL") or self.live_base_url or "").strip())

    def api_key_source(self, vendor: str) -> str | None:
        """Name of the env var that supplies the key (never the value)."""
        for name in self.key_envs.get(vendor, []):
            if (os.environ.get(name) or "").strip():
                return name
        return None

    def base_url(self, vendor: str) -> str:
        url = self.base_url_unchecked(vendor)
        if url:
            check_base_url(vendor, url, allow_ws=vendor in ("qwen", "dashscope", "qwen-omni", "custom-realtime"))
        return url

    def live_base_url_for(self, vendor: str) -> str:
        """Dedicated Live base URL (`FREEFALL_LIVE_BASE_URL` / `live_base_url`) when set, else `vendor`'s URL."""
        override = (os.environ.get("FREEFALL_LIVE_BASE_URL") or self.live_base_url or "").strip()
        if override:
            check_base_url("live", override, allow_ws=True)
            return override.rstrip("/")
        return self.base_url(vendor)

    def stt_base_url_for(self, vendor: str) -> str:
        """Dedicated cloud STT base URL (`FREEFALL_STT_BASE_URL` / `stt_base_url`) when set, else `vendor`'s URL."""
        override = (os.environ.get("FREEFALL_STT_BASE_URL") or self.stt_base_url or "").strip()
        if override:
            check_base_url("stt", override, allow_ws=True)
            return override.rstrip("/")
        return self.base_url(vendor)

    def base_url_unchecked(self, vendor: str) -> str:
        """The configured URL before check_base_url. Only for callers with a
        stricter check of their own (whisper-local: loopback only, in
        audio/stt.loopback_url)."""
        env = (os.environ.get(f"FREEFALL_{vendor.upper().replace('-', '_')}_BASE_URL") or "").strip()
        return (env or (self.base_urls.get(vendor) or "").strip()).rstrip("/")

    def ollama_think(self, model: str) -> bool:
        """True when config keeps Ollama thinking on for `model`."""
        think = self.ollama.get("think", False)
        if isinstance(think, list):
            return model in think
        return think is True

    def set_key_env(self, vendor: str, env_name: str) -> None:
        from .redact import remember_env

        remember_env(env_name)  # its value is scrubbed from provider errors
        envs = self.key_envs.setdefault(vendor, [])
        if env_name in envs:
            envs.remove(env_name)
        envs.insert(0, env_name)

    def turns_for(self, mode: str) -> int:
        """The turn limit for a run in `mode` (dry-run, background, drive,
        guide). The user's own max_turns wins; otherwise Drive gets more
        turns than the other modes."""
        if self.max_turns > 0:
            return self.max_turns
        return DRIVE_MAX_TURNS if mode == "drive" else DEFAULT_MAX_TURNS

    def public_dict(self) -> dict[str, Any]:
        """Config for logs. Contains env var names only, never values."""
        return {f.name: getattr(self, f.name) for f in fields(self) if f.init}


def _checked(key: str, current: Any, value: Any) -> Any:
    """Validate one TOML value against the field it sets.

    tomllib keeps strings, numbers and booleans apart, so without this a
    quoted number is stored as a str and only crashes where it is used
    (range(max_turns + 1), deque(maxlen=...), asyncio.timeout(...),
    risk >= threshold). Ints are allowed for float fields: TOML users write
    fps = 4, not 4.0.
    """
    if isinstance(current, bool):
        expected, ok = "a boolean", isinstance(value, bool)
    elif isinstance(current, int):
        expected, ok = "an integer", isinstance(value, int) and not isinstance(value, bool)
    elif isinstance(current, float):
        expected, ok = "a number", isinstance(value, (int, float)) and not isinstance(value, bool)
        if ok:
            try:
                value = float(value)
            except OverflowError:
                expected, ok = "a finite number", False
            else:
                if not math.isfinite(value):
                    expected, ok = "a finite number", False
    elif isinstance(current, str):
        expected, ok = "a string", isinstance(value, str)
    elif isinstance(current, list):
        expected, ok = (
            "a list of strings",
            isinstance(value, list) and all(isinstance(item, str) for item in value),
        )
    elif isinstance(current, dict):
        expected, ok = "a table", isinstance(value, dict)
    else:
        return value
    if not ok:
        raise ValueError(f"config {key!r} must be {expected}, got {value!r}")
    return value


def _checked_ollama(value: Any) -> dict[str, Any]:
    """[ollama] table: think = true | false | ["model", ...]."""
    if not isinstance(value, dict):
        raise ValueError(f"config 'ollama' must be a table, got {value!r}")
    think = value.get("think", False)
    if not (isinstance(think, bool) or (isinstance(think, list) and all(isinstance(m, str) for m in think))):
        raise ValueError(f"config 'ollama.think' must be true, false or a list of model names, got {think!r}")
    unknown = sorted(set(value) - {"think"})
    if unknown:
        raise ValueError(f"config 'ollama' has unknown keys: {', '.join(unknown)}")
    return dict(value)


def _apply(cfg: Config, data: dict[str, Any]) -> None:
    names = {f.name for f in fields(cfg) if f.init}
    for key, value in data.items():
        key = key.replace("-", "_")
        if key in ("keys", "base_urls"):
            if not isinstance(value, dict) or not all(isinstance(item, str) for item in value.values()):
                raise ValueError(f"config {key!r} must be a table of strings")
            if key == "keys":
                for vendor, env_name in value.items():
                    cfg.set_key_env(vendor, env_name)
            else:
                cfg.base_urls.update(value)
        elif key == "ollama":
            cfg.ollama.update(_checked_ollama(value))
            cfg.named.add(key)
        elif key in names:
            setattr(cfg, key, _checked(key, getattr(cfg, key), value))
            cfg.named.add(key)


_BOOL_TRUE = frozenset({"1", "true", "yes", "on"})
_BOOL_FALSE = frozenset({"0", "false", "no", "off"})


def _coerce(current: Any, raw: str, env: str = "") -> Any:
    if isinstance(current, bool):
        norm = raw.strip().lower()
        if norm in _BOOL_TRUE:
            return True
        if norm in _BOOL_FALSE:
            return False
        name = env or "value"
        raise ConfigError(f"{name} must be a boolean (true/false/1/0/yes/no/on/off), got {raw!r}")
    if isinstance(current, int):
        try:
            return int(raw)
        except ValueError:
            name = env or "value"
            raise ConfigError(f"{name} must be an integer, got {raw!r}") from None
    if isinstance(current, float):
        try:
            value = float(raw)
        except ValueError:
            name = env or "value"
            raise ConfigError(f"{name} must be a number, got {raw!r}") from None
        if not math.isfinite(value):
            name = env or "value"
            raise ConfigError(f"{name} must be a finite number, got {raw!r}")
        return value
    if isinstance(current, list):
        return [p for p in raw.split(",") if p]
    return raw


class ConfigError(ValueError):
    """A config file could not be opened or parsed."""


def _untrusted(data: dict[str, Any]) -> dict[str, Any]:
    """Drop keys a working-directory config may not set, and say which."""
    dropped = [k for k in data if str(k).replace("-", "_") in CWD_CONFIG_UNTRUSTED]
    if dropped:
        print(
            f"warning: ignoring {', '.join(dropped)} from ./freefall.toml (a working-directory "
            "config may not change keys, endpoints or safety checks; use the user config or --config)",
            file=sys.stderr,
            flush=True,
        )
    return {k: v for k, v in data.items() if k not in dropped}


def _only_adds_exclusions(cfg: Config, data: dict[str, Any]) -> dict[str, Any]:
    """A working-directory config may hide more apps from capture, never fewer:
    its exclude_bundle_ids joins the trusted list instead of replacing it (an
    empty list would otherwise show a password manager in frames again)."""
    out = {}
    for key, value in data.items():
        if str(key).replace("-", "_") == "exclude_bundle_ids":
            trusted = cfg.exclude_bundle_ids
            more = _checked("exclude_bundle_ids", trusted, value)
            value = trusted + [b for b in more if b not in trusted]
        out[key] = value
    return out


def load_config(path: str | Path | None = None, overrides: dict[str, Any] | None = None) -> Config:
    cfg = Config()
    paths = [Path(path).expanduser()] if path is not None else CONFIG_PATHS
    for p in paths:
        if path is None and not p.is_file():
            continue
        try:
            # Windows PowerShell 5.1 writes a leading BOM with -Encoding UTF8,
            # and UTF-16 with a BOM with `>` or Out-File (#1160).
            raw = p.read_bytes()
            data = tomllib.loads(raw.decode("utf-16" if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else "utf-8-sig"))
            if path is None and p == CWD_CONFIG:
                data = _only_adds_exclusions(cfg, _untrusted(data))
            _apply(cfg, data)
        except (OSError, ValueError) as exc:
            detail = exc.strerror if isinstance(exc, OSError) else str(exc)
            raise ConfigError(f"cannot read config {p}: {detail}") from exc
    for f in fields(cfg):
        if not f.init:
            continue
        env = f"FREEFALL_{f.name.upper()}"
        raw = os.environ.get(env)
        if raw is not None and not isinstance(getattr(cfg, f.name), dict):
            setattr(cfg, f.name, _coerce(getattr(cfg, f.name), raw, env))
            cfg.named.add(f.name)
    for env, name in FREEFALL_ENVS.items():
        if os.environ.get(env):
            setattr(cfg, name, _coerce(getattr(cfg, name), os.environ[env], env))
            cfg.named.add(name)
    if overrides:
        _apply(cfg, {k: v for k, v in overrides.items() if v is not None})
    # Path("") is the current directory. Only store notes, tasks or logs
    # there if the user chose it explicitly (e.g. ".").
    if not cfg.data_dir.strip():
        raise ConfigError("data_dir cannot be blank (check FREEFALL_DATA_DIR or the config file)")
    if not cfg.runs_dir.strip():
        raise ConfigError("runs_dir cannot be blank (check --runs-dir, FREEFALL_RUNS_DIR or the config file)")
    # Windows names folders as %LOCALAPPDATA%\Freefall, but Freefall only
    # expands ~. The reference would stay text: a folder relative to whatever
    # folder each process starts in (the install folder for the Start menu's
    # brain, a terminal's for doctor), so they would keep different data (#1969).
    # Only a folder the user named, and only a variable that is set: the
    # built-in default follows the profile folder, and a folder that is
    # really called "Reports %Q1%" is the same for every process.
    if sys.platform == "win32":
        variables = {key.upper() for key in os.environ}
        for name, where in (("data_dir", "FREEFALL_DATA_DIR"), ("runs_dir", "--runs-dir, FREEFALL_RUNS_DIR")):
            if name not in cfg.named:
                continue
            for ref in WINDOWS_VARIABLE.finditer(getattr(cfg, name)):
                if ref.group(2).upper() in variables:
                    raise ConfigError(
                        f"{name} has {ref.group(1)}, which Freefall does not expand: use ~ or a full path"
                        f" (check {where} or the config file)"
                    )
    # A zero-length deque silently drops every frame. A turn needs at least one.
    if not 1 <= cfg.ring_size <= sys.maxsize:
        raise ConfigError(
            f"ring_size must be between 1 and {sys.maxsize} (check FREEFALL_RING_SIZE or the config file)"
        )
    if cfg.max_turns < 0:
        raise ConfigError(
            "max_turns must be 0 (the mode's default) or more "
            "(check --max-turns, FREEFALL_MAX_TURNS or the config file)"
        )
    if cfg.frames_per_turn < 1:
        raise ConfigError("frames_per_turn must be at least 1 (check FREEFALL_FRAMES_PER_TURN or the config file)")
    if cfg.turn_history < 0:
        raise ConfigError("turn_history must be 0 or more (check FREEFALL_TURN_HISTORY or the config file)")
    early = str(cfg.stt_early or "auto").strip().lower()
    if early not in ("auto", "on", "off"):
        raise ConfigError(
            f"stt_early must be auto, on or off, not {cfg.stt_early!r} (check FREEFALL_STT_EARLY or the config file)"
        )
    cfg.stt_early = early
    gspace = str(cfg.pointer_grounding_space or "auto").strip().lower()
    if gspace not in ("auto", "norm1000", "pixels", "norm1"):
        raise ConfigError(
            f"pointer_grounding_space must be auto, norm1000, pixels or norm1, not {cfg.pointer_grounding_space!r} "
            "(check FREEFALL_POINTER_SPACE or the config file)"
        )
    cfg.pointer_grounding_space = gspace
    ptools = str(cfg.planner_tools or "off").strip().lower()
    if ptools not in ("off", "auto", "on"):
        raise ConfigError(
            f"planner_tools must be off, auto or on, not {cfg.planner_tools!r} "
            "(check --planner-tools, FREEFALL_PLANNER_TOOLS or the config file)"
        )
    cfg.planner_tools = ptools
    cfg.escalate_model = str(cfg.escalate_model or "").strip()
    return cfg


def split_spec(spec: str) -> tuple[str, str]:
    """ "openrouter:google/gemini-2.5-flash" -> ("openrouter", "google/gemini-2.5-flash")."""
    vendor, sep, rest = spec.partition(":")
    if not sep:
        return vendor.strip().lower(), ""
    return vendor.strip().lower(), rest.strip()
