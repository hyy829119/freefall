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
SELF_HOSTED = frozenset({"openai-compatible", "ollama", "lmstudio", "vllm", "nemotron"})
NEMOTRON_DEFAULT_URL = "http://127.0.0.1:8000/v1"  # decide/nemotron.py's default
UNKNOWN_ENDPOINT = "unknown"


def _loopback_server(cfg: Config, vendor: str) -> bool:
    try:
        url = cfg.base_url(vendor)
    except ValueError:
        return False
    if not url and vendor == "nemotron":
        url = NEMOTRON_DEFAULT_URL
    return _is_loopback(urlsplit(url).hostname)


def sanitize_endpoint(url: str) -> str:
    """Return `scheme://host[:port]` for an http(s) URL, else `unknown`.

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
    if scheme not in ("http", "https") or not host:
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
        raw = cfg.base_url_unchecked(vendor)
        if not raw and vendor == "nemotron":
            raw = NEMOTRON_DEFAULT_URL
        out[job] = sanitize_endpoint(raw)
    return out


def is_local(kind: str, spec: str, cfg: Config) -> bool:
    """True when `spec` keeps everything on this computer."""
    vendor, rest = split_spec(spec)
    if kind == "decider":
        if vendor in OFFLINE_DECIDERS:
            return True
        if vendor == "structured":  # structured:<provider spec>
            return bool(rest) and is_local("provider", rest, cfg)
        return vendor in SELF_HOSTED and _loopback_server(cfg, vendor)
    if vendor in OFFLINE_PROVIDERS:
        return True
    return vendor in SELF_HOSTED and _loopback_server(cfg, vendor)


# Speech-to-text that sends no audio anywhere: the scripted fake, and "off"
# (push to talk refused, audio/stt.py SpeechOff).
OFFLINE_STT = frozenset({"fake", "off"})


def stt_is_local(spec: str, cfg: Config) -> bool:
    """True when speech-to-text `spec` keeps the voice on this computer."""
    from ..audio import local_speech
    from ..audio.stt import LOCAL_VENDOR

    vendor, _ = split_spec(spec)
    if vendor in OFFLINE_STT or vendor == LOCAL_VENDOR or local_speech.is_local(spec):
        # whisper-local only ever talks to a loopback server (stt.loopback_url).
        return True
    return vendor == "openai-compatible" and _loopback_server(cfg, vendor)


def keep_local(cfg: Config) -> list[str]:
    """A planner on this computer keeps every job on it (public #1220).

    With Ollama, LM Studio, vLLM or another loopback server as the planner,
    the default safety checker (an OpenAI model) and the default speech-to-text
    (OpenAI) are not used just because a key for them is in the environment.
    The safety check falls back to the offline 'local' checker, and push to
    talk is off until a speech model on this computer is picked. A job the user
    named (config file, FREEFALL_* variable or flag, `cfg.named`) keeps
    what they named. Changes `cfg`; returns what it changed, in plain words.
    """
    if not is_local("provider", cfg.provider, cfg):
        return []
    return keep_unnamed_local(
        cfg, f"your model {cfg.provider} runs on this computer", "Settings > Voice, or --stt parakeet:v3"
    )


def keep_unnamed_local(cfg: Config, why: str, voice_hint: str = "--stt parakeet:v3") -> list[str]:
    """The safety check and speech-to-text the user did not name stay on this
    computer: the offline 'local' checker, and push to talk off. Used by
    keep_local, and by `serve --only-named-hosted` (the Windows client's
    bundled brain, which inherits the shell's keys: a key in the environment
    alone never sends anything to that company). `why` starts each note.
    Changes `cfg`; returns what it changed, in plain words.
    """
    notes = []
    if "decider" not in cfg.named and not is_local("decider", cfg.decider, cfg):
        notes.append(
            f"{why}, so the safety check uses the offline 'local' "
            f"checker instead of {cfg.decider} (set decider to choose a hosted one)"
        )
        cfg.decider = "local"
    if "stt" not in cfg.named and not stt_is_local(cfg.stt, cfg):
        notes.append(
            f"{why}, so push to talk does not send your voice to "
            f"{cfg.stt}: pick a speech model on this computer ({voice_hint}), "
            "or set stt to choose a hosted one"
        )
        cfg.stt = "off"
    return notes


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
