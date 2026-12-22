"""Which providers and deciders a caller may pick (public #957).

An MCP caller can name a provider or a decider for a task (`freefall_run_task`),
and the session client names the Live provider (`live.start`). Both choose
where screen frames and the microphone go, so the brain checks them against
the user's own configuration instead of taking the caller's word:

- the spec the brain itself runs with (`provider`, `decider`,
  `live_provider`), from the user's config, the environment or the launch
  flags;
- the specs the user lists in `allowed_providers` / `allowed_deciders`
  (user config or environment only: a cloned repo's config cannot add any,
  config.CWD_CONFIG_UNTRUSTED). An entry without a model (`openrouter`)
  allows any model of that vendor, and `*` allows any spec (the user opts
  out of the check);
- local ones that send nothing off this computer: the offline deciders, the
  scripted `fake` provider, and self-hosted servers (Ollama, LM Studio,
  vLLM, OpenAI-compatible, Nemotron) whose configured address is loopback.

Anything else is refused with a ValueError that says what is allowed. It is
never replaced by another backend.
"""

from __future__ import annotations

from urllib.parse import urlsplit

from ..config import Config, _is_loopback, split_spec

# Deciders that never call out: the offline keyword check and the test fake.
OFFLINE_DECIDERS = frozenset({"local", "heuristic", "none", "fake"})
# Providers that replay a script and send nothing anywhere.
OFFLINE_PROVIDERS = frozenset({"fake"})
# Vendors that talk to a server the user runs: local only when its configured
# address is loopback (Config.base_url, which the user config sets).
SELF_HOSTED = frozenset({"openai-compatible", "custom-realtime", "ollama", "lmstudio", "vllm", "nemotron", "http"})
NEMOTRON_DEFAULT_URL = "http://127.0.0.1:8000/v1"  # decide/nemotron.py's default
HTTP_DECIDER_DEFAULT_URL = "http://127.0.0.1:8199/v1"  # decide/http_decider.py's default
UNKNOWN_ENDPOINT = "unknown"


def _loopback_server(cfg: Config, vendor: str, *, kind: str | None = None) -> bool:
    try:
        has_live_override = getattr(cfg, "has_live_base_url_override", None)
        if vendor == "custom-realtime" or (
            kind == "live provider"
            and vendor == "openai-compatible"
            and callable(has_live_override)
            and has_live_override()
        ):
            url = cfg.live_base_url_for(vendor)
        else:
            url = cfg.base_url(vendor)
    except ValueError:
        return False
    if not url and vendor == "nemotron":
        url = NEMOTRON_DEFAULT_URL
    if not url and vendor == "http":
        url = HTTP_DECIDER_DEFAULT_URL
    return _is_loopback(urlsplit(url).hostname)


def sanitize_endpoint(url: str, *, allow_ws: bool = False) -> str:
    """Return `scheme://host[:port]` for an http(s) (or optionally ws(s)) URL, else `unknown`.

    Never echoes credentials, path, query or fragment so a separate client can
    disclose the real self-hosted destination safely (public #2286).
    """
    raw = (url or "").strip()
    if not raw or any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in raw):
        return UNKNOWN_ENDPOINT
    try:
        parts = urlsplit(raw)
        scheme = parts.scheme.lower()
        host = parts.hostname
        port = parts.port
    except ValueError:
        return UNKNOWN_ENDPOINT
    allowed = ("http", "https", "ws", "wss") if allow_ws else ("http", "https")
    if scheme not in allowed or not host:
        return UNKNOWN_ENDPOINT
    if any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in host):
        return UNKNOWN_ENDPOINT
    host_display = f"[{host}]" if ":" in host else host
    origin = f"{scheme}://{host_display}"
    if port is not None:
        origin = f"{origin}:{port}"
    return origin if len(origin) <= 256 else UNKNOWN_ENDPOINT


def _self_hosted_vendor(kind: str, spec: str | None) -> str | None:
    if not spec or not spec.strip():
        return None
    vendor, rest = split_spec(spec)
    if kind == "decider" and vendor == "structured":
        vendor, _ = split_spec(rest)
    return vendor if vendor in SELF_HOSTED else None


def self_hosted_endpoints(cfg: Config, *, voice_local: bool = False) -> dict[str, str]:
    """Sanitized endpoint origins for configured self-hosted jobs (public #2286)."""
    import os

    jobs = (
        ("provider", cfg.provider),
        ("decider", cfg.decider),
        ("stt", "" if voice_local else cfg.stt),
    )
    out: dict[str, str] = {}
    for job, spec in jobs:
        vendor = _self_hosted_vendor(job, spec)
        if vendor is None:
            continue
        if job == "stt":
            raw = (os.environ.get("FREEFALL_STT_BASE_URL") or getattr(cfg, "stt_base_url", "") or "").strip()
            if not raw:
                raw = cfg.base_url_unchecked(vendor)
        else:
            raw = cfg.base_url_unchecked(vendor)
        if not raw and vendor == "nemotron":
            raw = NEMOTRON_DEFAULT_URL
        elif not raw and vendor == "http":
            raw = HTTP_DECIDER_DEFAULT_URL
        out[job] = sanitize_endpoint(raw, allow_ws=(job == "stt"))
    return out


def is_local(kind: str, spec: str, cfg: Config) -> bool:
    """True when `spec` keeps everything on this computer."""
    vendor, rest = split_spec(spec)
    if kind == "decider":
        if vendor in OFFLINE_DECIDERS:
            return True
        if vendor == "structured":  # structured:<provider spec>
            return bool(rest) and is_local("provider", rest, cfg)
        return vendor in SELF_HOSTED and _loopback_server(cfg, vendor, kind=kind)
    if vendor in OFFLINE_PROVIDERS:
        return True
    return vendor in SELF_HOSTED and _loopback_server(cfg, vendor, kind=kind)


def _same(spec: str, allowed: str) -> bool:
    if allowed.strip() == "*":
        return True
    vendor, rest = split_spec(spec)
    a_vendor, a_rest = split_spec(allowed)
    if not a_vendor or vendor != a_vendor:
        return False
    return not a_rest or rest == a_rest


def configured(kind: str, cfg: Config) -> list[str]:
    """The specs the user chose for `kind`: provider, decider or live provider."""
    if kind == "decider":
        return [cfg.decider, *cfg.allowed_deciders]
    if kind == "live provider":
        return [cfg.live_provider, *cfg.allowed_providers]
    return [cfg.provider, *cfg.allowed_providers]


def check(kind: str, spec: object, cfg: Config) -> str:
    """`spec` if the user configured it or it is local, else ValueError."""
    if not isinstance(spec, str) or not spec.strip() or len(spec) > 256:
        raise ValueError(f"invalid {kind}")
    spec = spec.strip()
    allowed = [s for s in configured(kind, cfg) if isinstance(s, str) and s.strip()]
    if any(_same(spec, a) for a in allowed) or is_local(kind, spec, cfg):
        return spec
    setting = "allowed_deciders" if kind == "decider" else "allowed_providers"
    raise ValueError(
        f"{kind} {spec!r} is not allowed: a caller can choose only {', '.join(repr(a) for a in allowed)}"
        f" (add others to {setting} in your config) or one that stays on this computer"
    )
