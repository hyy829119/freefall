"""freefall run | doctor | replay | bench | serve | mcp | update"""

from __future__ import annotations

import argparse
import asyncio
import errno
import io
import json
import os
import sys
import threading
import time
from contextlib import aclosing
from functools import partial
from pathlib import Path
from typing import TextIO

from . import __version__, redact
from .config import ARK_SEED, Config, ConfigError, load_config, split_spec
from .platforms import THIS_COMPUTER

DEFAULT_PING_MODELS = {
    "openai": "openai:gpt-6-luna",
    "anthropic": "anthropic:claude-haiku-5-5",
    "gemini": "gemini:gemini-3.1-flash-lite",
    "openrouter": "openrouter:google/gemini-3.1-flash-lite",
    "ark": ARK_SEED,
    "deepseek": "deepseek:deepseek-flash",
}


# --------------------------------------------------------------------- helpers
def _apply_key_envs(cfg: Config, pairs: list[str] | None) -> None:
    for pair in pairs or []:
        vendor, sep, env = pair.partition("=")
        if not sep or not env:
            raise SystemExit(f"--key-env expects VENDOR=ENV_NAME, got {pair!r}")
        cfg.set_key_env(vendor.strip().lower(), env.strip())


def _config_from_args(args) -> Config:
    overrides = {
        "provider": getattr(args, "provider", None),
        "escalate_model": getattr(args, "escalate_model", None),
        "planner_tools": getattr(args, "planner_tools", None),
        "decider": getattr(args, "decider", None),
        "max_turns": getattr(args, "max_turns", None),
        "fps": getattr(args, "fps", None),
        "display": getattr(args, "display", None),
        "stt": getattr(args, "stt", None),
        "stt_language": getattr(args, "stt_language", None),
        "runs_dir": getattr(args, "runs_dir", None),
        "pointer": getattr(args, "pointer", None),
    }
    cfg = load_config(getattr(args, "config", None), overrides)
    from .audio.stt import normalize_language

    try:
        cfg.stt_language = normalize_language(cfg.stt_language)
    except ValueError as exc:
        raise SystemExit(str(exc)) from None
    if getattr(args, "exclude_app", None):
        cfg.exclude_bundle_ids = list(cfg.exclude_bundle_ids) + list(args.exclude_app)
    _apply_key_envs(cfg, getattr(args, "key_env", None))
    return cfg


def _key_vendor(spec: str) -> str | None:
    """The vendor whose key a spec needs (None = no key needed)."""
    vendor, rest = split_spec(spec)
    if vendor in {
        "local",
        "heuristic",
        "none",
        "fake",
        "nemotron",
        "http",
        "ollama",
        "lmstudio",
        "vllm",
        "openai-compatible",
        "whisper-local",
        "chatgpt",
        "codex",
        "parakeet",
        "canary",
        "whisper",
        "qwen3-asr",
        "windows",
    }:
        return None
    if vendor == "structured":
        return _key_vendor(rest)
    if vendor in {"jev", "typesafe"} and rest.startswith("openrouter:"):
        return "openrouter"
    return {
        "openai-decisions": "openai",
        "decisions": "openai",
        "jev": "typesafe",
        "claude": "anthropic",
        "google": "gemini",
        "gemini-live": "gemini",
        "gemini-computer-use": "gemini",
        "openai-responses": "openai",
        "openai-realtime": "openai",
        "realtime": "openai",
        "qwen": "dashscope",
        "qwen-omni": "dashscope",
        "dashscope": "dashscope",
    }.get(vendor, vendor)


def _vendor_has_key(cfg: Config, spec: str) -> bool:
    key_vendor = _key_vendor(spec)
    if key_vendor is None:
        return True
    try:
        return cfg.api_key(key_vendor) is not None
    except ValueError:
        return False


def _stt_has_key(cfg: Config) -> bool:
    key_vendor = _key_vendor(cfg.stt)
    return key_vendor is None or cfg.stt_api_key(key_vendor) is not None


def _stt_has_valid_key(cfg: Config) -> bool:
    try:
        return _stt_has_key(cfg)
    except ValueError:
        return False


# ---------------------------------------------------------------------- doctor
_MIC_QUERY_TIMEOUT_S = 5.0


def _windows_mic_check() -> tuple[str, str]:
    """Import sounddevice (initializing PortAudio) and verify 16 kHz mono PCM16 input (#2882)."""
    try:
        import sounddevice
    except ImportError:
        return "not checked", "--voice needs pip install 'freefall[voice]'"
    except Exception:
        return "unavailable", "--voice could not load PortAudio"

    try:
        sounddevice.check_input_settings(samplerate=16000, channels=1, dtype="int16")
    except TimeoutError:
        raise
    except Exception:
        return "unavailable", "--voice needs a default input supporting 16 kHz mono PCM16"
    return "ok", "--voice (default input supports 16 kHz mono PCM16)"


def _call_with_timeout(fn, timeout_s: float) -> tuple[str, str]:
    """Run a potentially blocking audio probe on a daemon thread with a hard deadline (#2882)."""
    import threading
    from concurrent.futures import Future

    result: Future[tuple[str, str]] = Future()

    def run() -> None:
        try:
            result.set_result(fn())
        except BaseException as exc:  # noqa: BLE001 - handed back to caller
            result.set_exception(exc)

    threading.Thread(target=run, name="doctor-mic-query", daemon=True).start()
    return result.result(timeout=timeout_s)


def _perm_checks_windows() -> list[tuple[str, str, str]]:
    """Windows has no TCC-style permission prompts; report what applies."""
    rows = []
    try:
        import ctypes

        elevated = bool(ctypes.windll.shell32.IsUserAnAdmin())
    except Exception:
        elevated = False
    rows.append(("Screen capture", "ok", "capture (no permission prompt on Windows)"))
    rows.append(
        (
            "Input injection",
            "ok" if elevated else "limited",
            "--live" + ("" if elevated else " (elevated targets need running as administrator)"),
        )
    )
    try:
        status, hint = _call_with_timeout(_windows_mic_check, _MIC_QUERY_TIMEOUT_S)
    except TimeoutError:
        status = "unverified"
        hint = (
            f"--voice: the 16 kHz mono PCM16 check did not finish"
            f" within {_MIC_QUERY_TIMEOUT_S:g} s (audio driver stuck?)"
        )
    rows.append(("Microphone", status, hint))
    return rows


def _perm_checks_macos() -> list[tuple[str, str, str]]:
    rows = []
    try:
        import Quartz as Q

        rows.append(("Screen Recording", "ok" if Q.CGPreflightScreenCaptureAccess() else "MISSING", "capture"))
        rows.append(
            (
                "Input Monitoring",
                "ok" if Q.CGPreflightListenEventAccess() else "MISSING",
                "user-input interrupt, Esc x2",
            )
        )
        rows.append(("Post events", "ok" if Q.CGPreflightPostEventAccess() else "MISSING", "--live injection"))
    except Exception as exc:
        rows.append(("Quartz", f"ERROR {exc}", ""))
    from .act.ax import is_trusted

    rows.append(("Accessibility", "ok" if is_trusted() else "MISSING", "AX inspect, --live injection"))
    try:
        import AVFoundation as AV

        status = AV.AVCaptureDevice.authorizationStatusForMediaType_(AV.AVMediaTypeAudio)
        names = {0: "not asked yet", 1: "restricted", 2: "DENIED", 3: "ok"}
        rows.append(("Microphone", names.get(int(status), str(status)), "--voice"))
    except Exception as exc:
        rows.append(("Microphone", f"unknown ({type(exc).__name__})", "--voice"))
    return rows


def _perm_checks() -> list[tuple[str, str, str]]:
    if sys.platform == "win32":
        return _perm_checks_windows()
    return _perm_checks_macos()


def _ping_specs(cfg: Config) -> list[str]:
    from .providers import VENDORS

    # Match adapters, not keys: Gemini Live shares a key with the text adapter.
    selected, _ = split_spec(cfg.provider)
    out = []
    for vendor, default in DEFAULT_PING_MODELS.items():
        try:
            has_key = bool(cfg.api_key(vendor))
        except ValueError:
            has_key = False
        if has_key:
            out.append(cfg.provider if VENDORS.get(selected) == VENDORS[vendor] else default)
    return out


async def _ping(spec: str, cfg: Config) -> tuple[bool, str]:
    from .providers import get_provider
    from .providers.base import Message

    try:
        p = get_provider(spec, cfg)
        t0 = time.perf_counter()
        first = None
        text = ""
        async for chunk in p.stream([Message("user", "Reply with the single word: ok")], max_tokens=20):
            if first is None:
                first = (time.perf_counter() - t0) * 1000
            text += chunk
        total = (time.perf_counter() - t0) * 1000
        if not text.strip():
            return False, "FAIL no text returned within the 20-token ping limit"
        return True, f"ok  first token {first or 0:.0f} ms, total {total:.0f} ms, reply {text.strip()[:20]!r}"
    except Exception as exc:
        return False, f"FAIL {type(exc).__name__}: {str(exc)[:160]}"


def _is_loopback(url: str) -> bool:
    import ipaddress
    from urllib.parse import urlparse

    host = (urlparse(url).hostname or "").strip().lower()
    if host in {"localhost", "::1"} or host.endswith(".localhost"):
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


MODEL_NOT_LISTED = " (configured model not listed)"


def _ollama_model_name(model: str) -> str:
    """Normalize Ollama model tags: default `:latest` when omitted."""
    parts = model.strip().split("/")
    if ":" not in parts[-1]:
        parts[-1] += ":latest"
    return "/".join(parts)


def _local_server_status(r, url: str, *, vendor: str = "", model: str = "") -> str:
    if r.status_code != 200:
        return f"HTTP {r.status_code} ({url})"
    try:
        payload = r.json()
    except Exception:
        return f"unexpected response ({url})"
    if not isinstance(payload, dict) or "data" not in payload:
        return f"unexpected response ({url})"
    data = payload["data"]
    if data is None:
        return f"reachable at {url} (0 models)"
    if not isinstance(data, list):
        return f"unexpected response ({url})"
    ids = [row["id"] for row in data if isinstance(row, dict) and isinstance(row.get("id"), str) and row["id"].strip()]
    status = f"reachable at {url} ({len(ids)} models)"
    if not model or not ids:
        return status
    if vendor == "ollama":
        if not all(isinstance(item, dict) and isinstance(item.get("id"), str) for item in data):
            return status
        model = _ollama_model_name(model)
        ids = [_ollama_model_name(name) for name in ids]
    return status if model in ids else status + MODEL_NOT_LISTED


async def _local_servers(cfg: Config, transport=None) -> list[tuple[str, str]]:
    import httpx

    from .redact import redact
    from .system_proxy import async_client

    remote_client = partial(httpx.AsyncClient, transport=transport) if transport else async_client
    out = []
    selected_vendor, selected_model = split_spec(cfg.provider)
    tag = selected_model.rsplit("/", 1)[-1].partition(":")[2].lower()
    if selected_vendor == "ollama" and (tag == "cloud" or tag.endswith("-cloud")):
        selected_model = ""
    # Loopback servers skip HTTP(S)_PROXY: a proxy cannot reach this Mac's localhost.
    # Keep connect fast (0.5 s) so closed ports do not stall doctor, while allowing
    # up to 5 s to read large model catalogs (e.g. Ollama with hundreds of models, #1838).
    probe_timeout = httpx.Timeout(5.0, connect=0.5)
    async with (
        httpx.AsyncClient(timeout=probe_timeout, trust_env=False, transport=transport) as local_c,
        remote_client(timeout=probe_timeout) as remote_c,
    ):
        # Probe the well-known local servers AND the configured provider's
        # server: an oMLX/LM Studio box on a custom port (e.g. :8095) was
        # reachable yet doctor reported "no model reachable" because only
        # the three default ports were ever checked.
        vendors = ["ollama", "lmstudio", "vllm"]
        if selected_vendor not in vendors and selected_vendor in LOCAL_SERVERS:
            vendors.append(selected_vendor)
        for vendor in vendors:
            try:
                url = cfg.base_url(vendor)
            except ValueError as exc:
                out.append((vendor, f"misconfigured: {exc}"))
                continue
            loopback = _is_loopback(url)
            c = local_c if loopback else remote_c
            model = selected_model if loopback and vendor == selected_vendor else ""
            key = None
            try:
                key = cfg.api_key(vendor)
            except ValueError:
                pass
            headers = {"authorization": f"Bearer {key}"} if key else None
            try:
                r = await c.get(f"{url}/models", headers=headers)
                out.append((vendor, _local_server_status(r, url, vendor=vendor, model=model)))
            except httpx.TransportError as exc:
                # Not on this computer: the reason may be the proxy, which the message then names.
                why = "" if loopback else f": {redact(str(exc))}"
                out.append((vendor, f"not running ({url}){why}"))
            except Exception:
                out.append((vendor, f"not running ({url})"))
    return out


LOCAL_SERVERS = {
    "ollama": ("Ollama", "ollama serve"),
    "lmstudio": ("LM Studio", "start the server in LM Studio"),
    "vllm": ("vLLM", "vllm serve <model>"),
    "openai-compatible": ("your local OpenAI-compatible server", "start it and load a model"),
}


def _local_up(local: list[tuple[str, str]]) -> set[str]:
    """Local servers that answered with at least one model: a server with none cannot run a turn."""
    return {v for v, s in local if s.startswith("reachable") and not s.endswith("(0 models)")}


KEY_ENV_FOR = {
    "openai": "OPENAI_API_KEY",
    "groq": "GROQ_API_KEY",
    "anthropic": "ANTHROPIC_API_KEY",
    "gemini": "GEMINI_API_KEY",
    "openrouter": "OPENROUTER_API_KEY",
    "ark": "ARK_API_KEY",
    "deepseek": "DEEPSEEK_API_KEY",
    "dashscope": "DASHSCOPE_API_KEY",
    "doubao": "ARK_API_KEY",
    "vercel": "AI_GATEWAY_API_KEY",
}

# Freefall.app: provider names in Settings -> brain vendor. Keys live in the
# login Keychain (service ai.freefall.app, account = env var name) and reach
# only the brain the app starts, as that process's environment.
APP_ID = "ai.freefall.app"
APP_PROVIDERS = {
    "openrouter": "openrouter",
    "openai": "openai",
    "anthropic": "anthropic",
    "gemini": "gemini",
    "qwen": "dashscope",
    "doubao": "ark",
    "deepseek": "deepseek",
    "vercel": "vercel",
    "vercel ai gateway": "vercel",
    "local": "ollama",
    "demo": "fake",
}
# Set by Freefall.app on the brain it starts: the key env var names it supplied
# from the Keychain (names only, never values). Present = the app started us.
APP_KEYS_ENV = "FREEFALL_APP_KEYS"


def app_keychain_service() -> str:
    return os.environ.get("FREEFALL_KEYCHAIN_SERVICE") or APP_ID


def _run_quiet(argv: list[str]):
    import subprocess

    try:
        return subprocess.run(argv, capture_output=True, text=True, timeout=5)
    except (OSError, subprocess.SubprocessError):
        return None


def app_selection(run=_run_quiet) -> tuple[str | None, bool | None]:
    """(provider picked in Freefall.app, is its key saved in the Keychain).

    Reads the app's settings and asks the Keychain whether an item exists
    (`security find-generic-password` without -g/-w: attributes only, the key
    is never read or printed, and there is no prompt)."""
    r = run(["/usr/bin/defaults", "read", APP_ID, "provider"])
    if r is None or r.returncode != 0 or not r.stdout.strip():
        return None, None
    name = r.stdout.strip()
    account = KEY_ENV_FOR.get(APP_PROVIDERS.get(name.lower(), ""))
    if account is None:
        return name, None
    k = run(["/usr/bin/security", "find-generic-password", "-s", app_keychain_service(), "-a", account])
    return name, (None if k is None else k.returncode == 0)


def selected_key_report(cfg: Config, app_provider: str | None, app_key_saved: bool | None) -> list[str]:
    """Plain words: the selected model, and whether its key is available. Never a key value."""
    lines = []
    key_vendor = _key_vendor(cfg.provider)
    if key_vendor is None:
        lines.append(f"Selected model: {cfg.provider} (needs no key)")
    else:
        env = " or ".join(cfg.key_envs.get(key_vendor, [])) or f"a {key_vendor} key"
        src = cfg.api_key_source(key_vendor)
        key_err: str | None = None
        if src:
            try:
                cfg.api_key(key_vendor)
            except ValueError as exc:
                key_err = str(exc)
        if key_err is not None:
            lines.append(
                f"Selected model: {cfg.provider}. FAIL: its key {env} in ${src} is invalid ({key_err}), so every "
                "request to a brain started here fails."
            )
        elif src:
            lines.append(f"Selected model: {cfg.provider}. Its key {env} is available here (from ${src}).")
        else:
            lines.append(
                f"Selected model: {cfg.provider}. FAIL: its key {env} is NOT set in this terminal, so every "
                "request to a brain started here fails."
            )
    if app_provider:
        account = KEY_ENV_FOR.get(APP_PROVIDERS.get(app_provider.lower(), ""))
        if account is None:
            lines.append(f"Freefall.app uses {app_provider}, which needs no key.")
        elif app_key_saved:
            lines.append(
                f"Freefall.app uses {app_provider}. Its key {account} is saved in the Keychain and goes "
                "only to the brain the app starts. A brain you start here reads this terminal instead."
            )
        elif app_key_saved is False:
            lines.append(
                f"FAIL: Freefall.app uses {app_provider}, but no {account} is saved in the app yet, so every "
                "request in the app fails. Paste it in Freefall > Settings > Models."
            )
        else:
            lines.append(f"Freefall.app uses {app_provider}; could not check the Keychain for {account}.")
    return lines


PERM_PANES = {
    "Screen Recording": (
        "Privacy_ScreenCapture",
        "Screen & System Audio Recording",
        "Freefall cannot see the screen, so the model gets no frames.",
    ),
    "Accessibility": ("Privacy_Accessibility", "Accessibility", "Freefall cannot press buttons or type in live mode."),
    "Input Monitoring": (
        "Privacy_ListenEvent",
        "Input Monitoring",
        "Esc twice (the stop key) and stop-on-touch do not work.",
    ),
    "Post events": ("Privacy_Accessibility", "Accessibility", "live mode cannot post clicks or keys."),
}


def _host_app() -> str:
    """Plain name of the app that owns this terminal's permissions."""
    term = os.environ.get("TERM_PROGRAM", "")
    return {
        "Apple_Terminal": "Terminal",
        "iTerm.app": "iTerm",
        "vscode": "Visual Studio Code (or Cursor)",
        "WezTerm": "WezTerm",
        "ghostty": "Ghostty",
        "WarpTerminal": "Warp",
    }.get(term, term or "your terminal app")


def _model_fixes(
    fixes: list[str],
    key_vendors: set[str],
    local_up: set[str],
    cfg: Config,
    app: tuple[str | None, bool | None],
) -> None:
    vendor, _ = split_spec(cfg.provider)
    usable = bool(key_vendors) or bool(local_up)
    if not usable and sys.platform == "win32":
        fixes.append(
            "No model is reachable. Set $env:OPENROUTER_API_KEY in PowerShell, start Ollama, or use your "
            "ChatGPT plan: install the Codex CLI, run codex login, then --provider chatgpt:. "
            "For an offline demo run freefall run --provider fake:demo --text hi"
        )
    elif not usable:
        fixes.append(
            "No model is reachable: no API key in the environment and no local server running. Pick one: "
            "export OPENROUTER_API_KEY=... (one key, many models), start Ollama (ollama serve), or "
            "use your ChatGPT plan: install the Codex CLI, run codex login, then --provider chatgpt:. "
            "Using the app instead? Paste the key in Freefall.app > Settings > Models; the app hands it "
            "only to the brain it starts, not to this terminal. To try it with no model at all: "
            "freefall run --provider fake:demo --text hi"
        )
    elif not _vendor_has_key(cfg, cfg.provider):
        # The key's vendor, not the spec's: claude:... and openai-responses:...
        # need the Anthropic and OpenAI keys the app's providers use.
        key_vendor = _key_vendor(cfg.provider) or vendor
        env = KEY_ENV_FOR.get(key_vendor, f"the {key_vendor} key")
        alt = next((DEFAULT_PING_MODELS[v] for v in DEFAULT_PING_MODELS if v in key_vendors), None)
        hint = f", or use a model you have a key for: --provider {alt}" if alt else ""
        fix = f"The configured model {cfg.provider} needs {env}, which is not set. Set {env} in your environment{hint}."
        app_name = app[0]
        if app_name and APP_PROVIDERS.get(app_name.lower()) != key_vendor:
            fix += f" This is only for a brain you start in this terminal: Freefall.app uses {app_name}."
        fixes.append(fix)
    elif vendor in LOCAL_SERVERS and vendor not in local_up:
        name, start = LOCAL_SERVERS[vendor]
        try:
            where = f" at {cfg.base_url(vendor)}"
        except ValueError:
            where = ""
        alt = next((f"--provider {v}:<model>" for v in LOCAL_SERVERS if v in local_up), None)
        alt = alt or next(
            (f"--provider {DEFAULT_PING_MODELS[v]}" for v in DEFAULT_PING_MODELS if v in key_vendors), None
        )
        hint = f", or use a model that is ready: {alt}" if alt else ""
        fixes.append(
            f"The configured model {cfg.provider} runs on {name}, which is not serving any model{where}. "
            f"Start it ({start}) and load a model{hint}."
        )


def doctor_fixes(
    perms: list[tuple[str, str, str]],
    key_vendors: set[str],
    local_up: set[str],
    cfg: Config,
    host_app: str = "your terminal app",
    app: tuple[str | None, bool | None] = (None, None),
) -> list[str]:
    """Plain-word fixes for what `doctor` found. Empty list = nothing to fix.

    `app` is app_selection(): the provider picked in Freefall.app and whether
    its key is saved. A keyed provider with no key fails every request, so it
    is always a fix, never "All good"."""
    fixes: list[str] = []
    for name, status, _why in perms:
        if name == "Microphone":
            if status == "DENIED":
                fixes.append(
                    f"Microphone is blocked for {host_app}. Only needed for --voice. Turn it on in "
                    "System Settings > Privacy & Security > Microphone, then restart the app."
                )
            continue
        if status == "ok" or name not in PERM_PANES:
            continue
        pane, label, effect = PERM_PANES[name]
        fixes.append(
            f"{name} is off, so {effect} Open System Settings > Privacy & Security > {label}, turn on "
            f"{host_app}, then quit and reopen it. Shortcut: "
            f"open 'x-apple.systempreferences:com.apple.preference.security?{pane}'"
        )
    _model_fixes(fixes, key_vendors, local_up, cfg, app)
    app_name, app_key_saved = app
    app_account = KEY_ENV_FOR.get(APP_PROVIDERS.get((app_name or "").lower(), ""))
    if app_name and app_account and app_key_saved is False:
        fixes.append(
            f"Freefall.app uses {app_name}, which needs {app_account}, but none is saved in the app, so "
            f"every request in the app fails. Paste the key in Freefall > Settings > Models, or pick "
            "Local there to use Ollama on this Mac with no key."
        )
    return fixes


def visibility_report(cfg: Config, brain_up: bool) -> list[str]:
    """Why the on-screen cursor/buddy/pointer may not be visible.

    Pure function of config + brain reachability (no screen control): the
    companion cursor is drawn by Freefall's overlay, which only exists
    while the app runs and connects to a brain; the `point "..."` lane
    needs an explicit pointer model. When neither is active, acting still
    works (click/type lines) but nothing moves on screen to show it."""
    lines: list[str] = []
    if cfg.pointer:
        lines.append(f'Pointer lane: on ({cfg.pointer}). `point "..."` lines move the mouse via the pointer model.')
    else:
        lines.append(
            'Pointer lane: off (default). `point "..."` lines are refused with feedback, and no '
            "pointer model moves the mouse. Enable it with FREEFALL_POINTER=dexter (needs a Dexter "
            'server) or pointer = "dexter" in your config.'
        )
    if brain_up:
        lines.append(
            "Companion cursor: the brain is reachable, so Freefall's buddy/cursor overlay can "
            "show. If you still see nothing, check Settings > Show buddy / Follow cursor and that "
            "drawings are on."
        )
    else:
        lines.append(
            "Companion cursor: NOTHING TO DRAW ON. No brain is listening on 127.0.0.1:8765, so "
            "Freefall cannot connect and its buddy/cursor overlay stays hidden. Start the app "
            "(it starts its own brain) or run: freefall serve"
        )
    return lines


def doctor_notes(cfg: Config) -> list[str]:
    """Things that work but could be better. Not problems."""
    notes = []
    if not _vendor_has_key(cfg, cfg.decider):
        notes.append(
            f"The safety checker {cfg.decider} has no key, so Freefall uses the offline 'local' checker. "
            "That works; set OPENAI_API_KEY for a smarter one."
        )
    return notes


def pointer_check(cfg: Config, probe=None) -> tuple[str, str | None]:
    """(status line, fix or None) for the pointer lane. Sends no frames."""
    if not cfg.pointer or cfg.pointer.strip().lower() in ("off", "none"):
        return (
            "off (optional: FREEFALL_POINTER=grounding:<provider:model> or "
            "FREEFALL_POINTER=dexter and FREEFALL_DEXTER_URL=ws://host:port/ws)",
            None,
        )
    from .point import PointerError, grounding_spec, pointer_url
    from .point.dexter import cleartext_remote
    from .point.dexter import probe as dexter_probe

    vendor, _ = split_spec(cfg.pointer)
    if vendor == "grounding":
        from .point import local_grounding

        try:
            target = grounding_spec(cfg.pointer, cfg)
        except PointerError as exc:
            return f"MISCONFIGURED: {exc}", f"The pointer lane is on but {exc}."
        tv, tm = split_spec(target)
        space = cfg.pointer_grounding_space
        refine = ", coarse-to-fine crop refine on" if cfg.pointer_grounding_refine else ""
        if tv == "local":
            if not local_grounding.installed(tm):
                return (
                    f"NOT INSTALLED: local grounding model {tm}",
                    f"Download {tm} in Settings > Models or run `freefall grounding-model install {tm}`.",
                )
            if not local_grounding.runtime_available():
                return (
                    f"NEEDS RUNTIME: {tm} weights ready, llama-server missing",
                    "Click Auto setup in Settings > Models, or install llama.cpp and set FREEFALL_LLAMA_SERVER.",
                )
            return f"grounding ok, local:{tm} (space={space}{refine}). Runs on 127.0.0.1 via llama-server.", None
        key_vendor = _key_vendor(target)
        if key_vendor is not None:
            try:
                has_key = cfg.api_key(key_vendor) is not None
            except ValueError as exc:
                return f"MISCONFIGURED: {target} key is invalid ({exc})", f"Fix the API key for {target}."
            if not has_key:
                env = (cfg.key_envs.get(key_vendor) or [KEY_ENV_FOR.get(key_vendor, f"{key_vendor.upper()}_API_KEY")])[
                    0
                ]
                return (
                    f"MISCONFIGURED: {target} needs {env}",
                    f"The grounding pointer {target} needs {env}, or switch to a local grounding server "
                    "(for example FREEFALL_POINTER=grounding:local:holo3.1:4b).",
                )
        return f"grounding ok, {target} (space={space}{refine}). Sends frames only on `point` calls.", None

    try:
        url = pointer_url(cfg.pointer, cfg)
    except PointerError as exc:
        return f"MISCONFIGURED: {exc}", f"The pointer lane is on but {exc}."
    try:
        dexter_key = cfg.api_key("dexter")
    except ValueError as exc:
        return f"MISCONFIGURED: {exc}", f"Fix FREEFALL_DEXTER_KEY ({exc})."
    try:
        status = asyncio.run((probe or dexter_probe)(url, dexter_key))
    except PointerError as exc:
        return f"NOT REACHABLE: {exc}", (
            f"The pointer lane is on but no dexter-server answers at {url}. Start one (on a Mac: "
            "dexter-server serve --host 127.0.0.1 --port 8770 --device mlx), fix FREEFALL_DEXTER_URL, "
            "or unset FREEFALL_POINTER."
        )
    line = f"{url} ok, {status}"
    if cleartext_remote(url):
        line += " (WARNING: ws:// to another host sends app frames unencrypted; use wss:// or an SSH tunnel)"
    return line + ". Frames flow only from a client with a target app.", None


LOCAL_STT_START = (
    "whisper-server --host 127.0.0.1 --port 8178 --inference-path /v1/audio/transcriptions -l auto -m <model.bin>"
)


def voice_check(cfg: Config, probe=None) -> tuple[str, str | None]:
    """(status line, fix or None) for speech-to-text. Sends no audio."""
    from .audio import local_speech
    from .audio.stt import LOCAL_VENDOR, language_name, probe_local

    vendor, _ = split_spec(cfg.stt)
    try:
        lang = f", language {language_name(cfg.stt_language)}" if cfg.stt_language else ", language auto"
    except ValueError as exc:
        return (
            f"{cfg.stt}, speech language refused: {exc}",
            "Set an ISO 639-1 language code such as en, zh, es or fr (or leave blank for auto-detect).",
        )
    if vendor == "fake":
        return f"{cfg.stt} (scripted, no audio is sent anywhere){lang}", None
    if vendor == "windows":
        if sys.platform != "win32":
            return (
                f"{cfg.stt}, Windows built-in offline speech (unavailable on this OS){lang}",
                "Windows built-in offline speech (windows:...) only runs on Windows. Choose another speech model.",
            )
        return f"{cfg.stt}, audio stays on {THIS_COMPUTER}: Windows built-in offline recognition{lang}", None
    if local_speech.is_local(cfg.stt):
        # Built-in on-device model: check the runtime and the weights, nothing is sent.
        issue = local_speech.problem(cfg.stt)
        status = "ready" if issue is None else "not ready"
        return f"{cfg.stt}, audio stays on this device: {status}{lang}", issue
    if vendor != LOCAL_VENDOR:
        try:
            url_vendor = "qwen" if vendor == "dashscope" else ("ark" if vendor == "doubao" else vendor)
            url = cfg.stt_base_url_for(url_vendor) or vendor
            key = _key_vendor(cfg.stt)
            missing = key is not None and not _stt_has_key(cfg)
        except ValueError as exc:
            return (
                f"{cfg.stt}, speech API config refused: {exc}{lang}",
                "Set an https:// or wss:// URL (or http:// / ws:// on this PC only) and a clean API key for speech-to-text.",
            )
        where = "sent to " + redact.redact(url)
        line = f"{cfg.stt}, audio is {where}{lang}" + (" (key missing)" if missing else "")
        fix = None
        if missing:
            fix = (
                f"Voice uses {cfg.stt}, which needs {KEY_ENV_FOR.get(key, 'a ' + key + ' key')}. Set it, or keep "
                f"the voice on {THIS_COMPUTER} with a local Whisper server: --stt whisper-local "
                "(README: Voice that stays on your Mac)."
            )
        return line, fix
    base = cfg.base_url_unchecked(LOCAL_VENDOR)
    status = asyncio.run((probe or probe_local)(base))
    line = f"{cfg.stt}, audio stays on {THIS_COMPUTER}: {status}{lang}"
    if status.startswith("answers"):
        return line, None
    if status.startswith("REFUSED"):
        return line, (
            f"The local speech-to-text URL is not on {THIS_COMPUTER} or was refused. Set "
            "FREEFALL_WHISPER_LOCAL_BASE_URL=http://127.0.0.1:8178/v1."
        )
    return line, (
        f"Voice is set to stay on {THIS_COMPUTER}, but no local Whisper server answers at {base}. "
        f"Start one (README: Voice that stays on your Mac): {LOCAL_STT_START}"
    )


def chatgpt_plan_check(cfg: Config, find=None, status=None, refusals=None, env=None) -> tuple[str, str | None]:
    """(status line, fix or None) for "Use my ChatGPT plan". Runs only
    `codex login status` and reports its category: never a token, never the
    CLI's own output, and Codex's credential files are never opened. A Codex
    the lookup refused is named with the reason, not hidden as "not found"
    (public #3567)."""
    from .providers import chatgpt

    codex = (find or chatgpt.find_codex)(cfg)
    selected = split_spec(cfg.provider)[0] in ("chatgpt", "codex")
    if not codex:
        if chatgpt.ownership_issue():
            line = "Codex CLI lookup skipped (file ownership checks unavailable on this platform)"
            fix = "Freefall cannot verify Codex CLI file ownership. Choose another provider."
            return line, fix if selected else None
        refused = (refusals or chatgpt.codex_refusals)(cfg)
        if refused:
            line = "Codex CLI found but not used: " + "; ".join(refused)
            if sys.platform == "win32":
                who = "you, SYSTEM or Administrators"
                install = (
                    "only you, SYSTEM and Administrators can change it (npm i -g "
                    "@openai/codex in your own profile, or the Codex installer)"
                )
            else:
                who = "you or root"
                install = "only you or root can change it (for example, npm i -g @openai/codex)"
            fix = (
                f"Freefall runs only a Codex CLI it can check that nobody but {who} can change: "
                + "; ".join(refused)
                + f". Install Codex where {install}, or have the other account's entry "
                "taken off that folder's permissions. codex_bin / FREEFALL_CODEX_BIN gets the same check."
            )
            return line, fix if selected else None
        return (
            "Codex CLI not found (optional: lets Freefall use your ChatGPT plan, provider chatgpt:)",
            chatgpt.INSTALL_HINT if selected else None,
        )
    state = (status or chatgpt.login_status)(codex)
    words = {
        "chatgpt": "signed in with ChatGPT",
        "api-key": "signed in with an API key (not a ChatGPT plan)",
        "signed-out": "not signed in",
        "unknown": "sign-in state unknown",
    }[state]
    line = f"Codex CLI at {codex}, {words}" + ("; selected" if selected else "; use it with --provider chatgpt:")
    fix = None
    if selected and state in ("signed-out", "unknown"):
        fix = f"The ChatGPT plan is selected but the Codex CLI is {words}. {chatgpt.sign_in_hint(codex, env)}"
    return line, fix


def agent_accounts_check(detect=None) -> list[str]:
    """`codex login status`, `claude auth status` and `agy login --status`, at
    once, each with a deadline; categories only, no credential file opened."""
    from . import accounts

    return accounts.summary((detect or accounts.detect)())


def _port_open(host: str, port: int) -> bool:
    import socket

    with socket.socket() as s:
        s.settimeout(0.3)
        return s.connect_ex((host, port)) == 0


def cmd_doctor(args) -> int:
    cfg = _config_from_args(args)
    print(f"freefall {__version__} doctor\n")
    print("Permissions (granted to the app that runs this terminal):")
    perms = _perm_checks()
    for name, status, why in perms:
        print(f"  {name:<17} {status:<14} {why}")
    try:
        from .capture.displays import cursor_position, list_displays

        print("\nDisplays:")
        unit = "px" if sys.platform == "win32" else "pt"
        for d in list_displays():
            main = " main" if d.is_main else ""
            print(
                f"  id {d.display_id}{main}: origin ({d.x:.0f},{d.y:.0f}) {d.width_pt:.0f}x{d.height_pt:.0f} {unit} @{d.scale:g}x"
            )
        cx, cy = cursor_position()
        print(f"  cursor at ({cx:.0f},{cy:.0f})")
    except Exception as exc:
        print(f"\nDisplays: error {exc}")
    print("\nProvider keys (env var names only, values never printed):")
    for vendor in (
        "openai",
        "groq",
        "anthropic",
        "gemini",
        "openrouter",
        "ark",
        "deepseek",
        "dashscope",
        "doubao",
        "vercel",
        "openai-compatible",
        "typesafe",
        "deepgram",
    ):
        src = cfg.api_key_source(vendor)
        if src:
            try:
                cfg.api_key(vendor)
            except ValueError as exc:
                status = f"INVALID in ${src} ({exc})"
            else:
                status = f"found in ${src}"
        else:
            status = "missing (" + " | ".join(cfg.key_envs.get(vendor, [])) + ")"
        print(f"  {vendor:<18} {status}")
    from .system_proxy import problems as proxy_problems

    for line in proxy_problems():
        print(f"\nProxy: {line} Model calls that need it will fail.")
    print("\nLocal OpenAI-compatible servers:")
    local = asyncio.run(_local_servers(cfg))
    for vendor, status in local:
        print(f"  {vendor:<18} {status}")
    print(f"\nConfigured: provider={cfg.provider} decider={cfg.decider} stt={cfg.stt}")
    selection = (None, None) if sys.platform == "win32" else app_selection()
    for line in selected_key_report(cfg, *selection):
        print(line)
    brain_up = _port_open("127.0.0.1", 8765)
    if sys.platform == "win32":
        how = "start with freefall serve"
    else:
        how = "Freefall.app starts one by itself; by hand: freefall serve"
    print("Brain on 127.0.0.1:8765: " + ("running" if brain_up else f"not running ({how})"))
    failed_pings = []
    selected = split_spec(cfg.provider)
    selected_answered = False
    if args.ping:
        print("\nPing (tiny text requests, provider charges may apply):")
        specs = args.ping_spec or _ping_specs(cfg)
        for spec in specs:
            ok, message = asyncio.run(_ping(spec, cfg))
            print(f"  {spec:<40} {message}")
            if not ok:
                failed_pings.append(spec)
            elif split_spec(spec) == selected:
                selected_answered = True
    point_line, point_fix = pointer_check(cfg)
    print(f"Pointer lane: {point_line}")
    for line in visibility_report(cfg, brain_up):
        print(f"  {line}")
    voice_line, voice_fix = voice_check(cfg)
    print(f"Voice (speech-to-text): {voice_line}")
    plan_line, plan_fix = chatgpt_plan_check(cfg)
    print(f"ChatGPT plan: {plan_line}")
    print(f"Agent CLIs signed in on {THIS_COMPUTER} (their own status command only):")
    for line in agent_accounts_check():
        print(f"  {line}")
    from . import datadir

    for line in datadir.report(cfg.data_dir):
        print(line)
    keys = set()
    for v in KEY_ENV_FOR:
        try:
            if cfg.api_key(v):
                keys.add(v)
        except ValueError:
            pass
    up = _local_up(local)
    if "signed in with ChatGPT" in plan_line:
        up.add("chatgpt")  # the user's ChatGPT plan is a usable model with no key
    fixes = doctor_fixes(perms, keys, up, cfg, _host_app(), selection)
    if failed_pings:
        fixes.append(f"Check the ping results above for {', '.join(failed_pings)}. Verify the model name and access.")
    vendor, _ = selected
    if dict(local).get(vendor, "").endswith(MODEL_NOT_LISTED):
        server_name = LOCAL_SERVERS[vendor][0] if vendor in LOCAL_SERVERS else vendor
        message = f"{server_name} did not list the configured model {cfg.provider}."
        if vendor == "ollama":
            fixes.append(
                f"{message} Run ollama list to check the name and tag. Select a listed model or pull the one you want."
            )
        elif selected_answered:
            print(f"\nNote: {message} It answered the text ping and may be an alias.")
        elif cfg.provider in failed_pings:
            fixes.append(f"{message} Its text ping failed. Check the exact ID or select a listed model.")
        else:
            fixes.append(
                f"{message} Check the exact ID. To test a possible alias, run "
                "freefall doctor --ping --ping-spec with the configured provider and model ID."
            )
    if point_fix:
        fixes.append(point_fix)
    if voice_fix:
        fixes.append(voice_fix)
    if plan_fix:
        fixes.append(plan_fix)
    for note in doctor_notes(cfg):
        print(f"\nNote: {note}")
    if not fixes:
        print('\nAll good. Try a safe dry run: freefall run --text "open the Downloads folder"')
    else:
        print(f"\nTo fix ({len(fixes)}):")
        for i, fix in enumerate(fixes, 1):
            print(f"  {i}. {fix}")
    return 0


# ------------------------------------------------------------------------- run
def watch_user_input(brain, executor, loop):
    """Connect the CLI input monitor to the brain. Returns the monitor's
    on_user_input hook: each event goes to brain.interrupt on the loop. A
    type line stops only on a takeover the brain did not ignore (not on the
    keys that answer a terminal confirmation, which the raw monitor count
    would include)."""
    executor.user_event_count = lambda: brain.takeovers

    def on_user_input(kind, keycode=None, at=None):
        # `at`: when the monitor saw the key (UserInputMonitor.handle), else
        # now, on the monitor's thread. The loop may be busy and handle it
        # much later (Brain._answers_prompt).
        loop.call_soon_threadsafe(brain.interrupt, f"user {kind}", keycode, time.monotonic() if at is None else at)

    return on_user_input


async def _run_async(args, cfg: Config) -> int:
    from .act.backend import make_input_backend
    from .act.executor import Executor
    from .brain import Brain, BrainConfig, Printer, RunResult, timing_table
    from .capture.backends import make_backend
    from .capture.capturer import Capturer
    from .capture.displays import cursor_position, pick_display
    from .capture.gate import ChangeGate
    from .capture.ring import FrameRing
    from .clock import SessionClock
    from .decide import get_decider
    from .providers import get_provider
    from .providers._http import aclose_all
    from .safety import KillSwitch, SafetyGate, terminal_confirm
    from .tasks import TaskStore, queue
    from .telemetry import Telemetry

    live = bool(args.live)
    clock = SessionClock()
    out = Printer(clock)
    tele = Telemetry(cfg.runs_dir, clock)
    mode = "LIVE" if live else "dry-run (nothing is injected)"
    out(f"freefall {__version__} | mode={mode} | session {tele.session_id}")

    provider = get_provider(cfg.provider, cfg)
    decider_spec = cfg.decider
    if not _vendor_has_key(cfg, decider_spec):
        out(f"decider {decider_spec}: key missing, using offline 'local' decider")
        decider_spec = "local"
    decider = get_decider(decider_spec, cfg)
    out(f"provider={provider.name} decider={getattr(decider, 'name', decider_spec)}")
    tele.event(
        "session",
        version=__version__,
        live=live,
        provider=provider.name,
        decider=decider_spec,
        config={k: v for k, v in cfg.public_dict().items() if k not in {"key_envs", "base_urls"}},
    )

    try:
        display = pick_display(cfg.display)
        backend = make_backend(args.capture_backend, cfg.exclude_bundle_ids)
    except Exception as exc:
        out(f"capture unavailable: {exc}")
        tele.close()
        return 2
    killswitch = KillSwitch()
    exec_backend = make_input_backend(live)
    executor = Executor(exec_backend, clock, killswitch, live=live)
    call_soon = asyncio.get_running_loop().call_soon_threadsafe

    def capture_lost() -> None:
        # Block new input immediately. Release held input on the planner
        # thread even if the model never sends another token.
        killswitch.trigger("screen capture failed")
        call_soon(executor.release_all)

    if live and sys.platform == "win32":
        from .capture.displays import list_displays

        # Refuse a pointer line whose display moved since its frame (#1660).
        executor.live_displays = list_displays

    ring = FrameRing(cfg.ring_size)
    capturer = Capturer(
        backend,
        display,
        clock,
        ring,
        fps=cfg.fps,
        max_edge=cfg.max_edge,
        jpeg_quality=cfg.jpeg_quality,
        gate=ChangeGate(cfg.change_threshold, cfg.heartbeat_s),
        on_capture_lost=capture_lost,
    )
    unit = "px" if sys.platform == "win32" else "pt"
    out(
        f"capture: {backend.name} display {display.display_id} {display.width_pt:.0f}x{display.height_pt:.0f} {unit} "
        f"@{display.scale:g}x, <= {cfg.max_edge} px, {cfg.fps:g} fps max, change-gated"
    )
    capturer.start()

    def new_gate() -> SafetyGate:
        return SafetyGate(
            decider,
            threshold=cfg.risk_threshold,
            timeout_s=cfg.risk_timeout_s,
            mode=cfg.risk_check,
            confirm=terminal_confirm,
            live=live,
            confirmations=cfg.confirmations and not getattr(args, "no_confirm", False),
            fast_path=cfg.risk_fast_path,
        )

    tasks = TaskStore(Path(cfg.data_dir) / "tasks.sqlite", session=tele.session_id)
    from .act.ax import element_chain
    from .act.focus import make_front_app
    from .act.win_focus import read_windows_focus_snapshot
    from .point import get_pointer, pointer_requires_private

    cli_pointer = None
    if cfg.pointer and not pointer_requires_private(cfg.pointer):
        cli_pointer = get_pointer(cfg.pointer, cfg)

    def new_brain() -> Brain:
        return Brain(
            provider=provider,
            escalation_provider=get_provider(cfg.escalate_model, cfg) if cfg.escalate_model else None,
            decider=decider,
            ring=ring,
            executor=executor,
            gate=new_gate(),
            clock=clock,
            telemetry=tele,
            tasks=tasks,
            killswitch=killswitch,
            printer=out,
            pointer=cli_pointer,
            cursor=cursor_position,
            ax_chain=None if sys.platform == "win32" else element_chain,
            # Keyboard lines after a terminal confirmation go back to the target
            # app first (issue #236). Live only: dry-run never asks.
            front_app=make_front_app() if live else None,
            focus_reader=read_windows_focus_snapshot if sys.platform == "win32" else None,
            config=BrainConfig(
                planner_tools=cfg.planner_tools,
                max_turns=cfg.turns_for("drive" if live else "dry-run"),
                max_seconds=cfg.max_seconds,
                max_tokens=cfg.max_tokens,
                frames_per_turn=cfg.frames_per_turn,
                app_response_timeout_s=cfg.app_response_timeout_s,
                coordinate_space=cfg.coordinate_space,
                language=cfg.stt_language,
                dry_run=not live,
                show_events=not args.quiet,
                adaptive_reasoning=getattr(cfg, "adaptive_reasoning", False),
                reasoning_effort=getattr(cfg, "reasoning_effort", ""),
                reasoning_effort_high=getattr(cfg, "reasoning_effort_high", "medium"),
                turn_history=getattr(cfg, "turn_history", 4),
                compare_prev_frame=getattr(cfg, "compare_prev_frame", True),
                single_frame_crosshair=getattr(cfg, "single_frame_crosshair", True),
                state_diff=getattr(cfg, "state_diff", True),
                post_reflect=getattr(cfg, "post_reflect", "auto"),
                reflect_effort=getattr(cfg, "reflect_effort", "low"),
                reflect_max_tokens=getattr(cfg, "reflect_max_tokens", 2048),
                fast_burst_max_turns=getattr(cfg, "fast_burst_max_turns", 8),
                rolling_memory=getattr(cfg, "rolling_memory", True),
                memory_max_tokens=getattr(cfg, "memory_max_tokens", 32768),
                reasoning_rescue=getattr(cfg, "reasoning_rescue", True),
            ),
        )

    brain = new_brain()
    active_brain = [brain]
    monitor = None
    if not args.no_tap:
        from .act.interrupt import UserInputMonitor

        loop = asyncio.get_running_loop()
        executor.user_event_count = lambda: active_brain[0].takeovers

        def on_user_input(kind, keycode=None, at=None):
            loop.call_soon_threadsafe(
                active_brain[0].interrupt, f"user {kind}", keycode, time.monotonic() if at is None else at
            )

        monitor = UserInputMonitor(
            killswitch,
            on_user_input=on_user_input if live else None,
            on_kill=lambda: loop.call_soon_threadsafe(out, "KILL SWITCH: Esc x2, stopping"),
        ).start()
        brain.user_idle = monitor.idle_for
        if monitor.error:
            out(f"warning: {monitor.error}; Esc x2 and user-input interruption are OFF")
            if live:
                out("refusing --live without the input monitor")
                monitor.stop()
                tasks.close()
                tele.close()
                await aclose_all()
                capturer.stop()
                return 2
        else:
            out(
                "input tap on: Esc twice within 1 s stops everything"
                + ("; your input pauses the agent" if live else "")
            )

    texts = _task_texts(args)
    task_text = texts[0] if texts else None
    listed = queue.from_texts(texts) if texts else queue.TaskList([])
    voice_task = None
    from .act.console_exit import ConsoleExitRelease

    # Closing the console or Ctrl+Break skips the finally below on Windows (#1641).
    console_exit = ConsoleExitRelease(executor.release_all, killswitch.trigger)
    if sys.platform == "win32":
        # Input goes through the handler's gate, so a post under way when the
        # console closes is waited for and let go, and nothing posts after.
        executor.backend = console_exit.gate(executor.backend)
    console_exit.start()
    results: list[RunResult] = []
    ended = queue.ListResult()
    n = 0
    try:
        if args.voice or args.voice_file:
            from .audio.voice import TranscriptionFailed, VoiceDecisionFailed

            try:
                task_text = await _voice_start(args, cfg, decider, brain, out)
            except TranscriptionFailed as exc:
                out(
                    f"speech-to-text failed: {exc}; check the speech-to-text service, its key and the network. Nothing to do"
                )
                return 3
            except VoiceDecisionFailed:
                out(
                    "voice decision failed. Speech was transcribed, but the model could not tell "
                    "whether you were addressing Freefall. Check --decider and try again."
                )
                return 3
            except Exception as exc:
                out(f"voice input unavailable: {exc}")
                return 2
            if task_text is None:
                out("no utterance addressed to the agent; nothing to do")
                return 1
            voice_task = brain._voice_task  # type: ignore[attr-defined]
            listed = queue.TaskList([task_text])
        if not task_text:
            out("nothing to do: pass --text or --voice/--voice-file")
            return 2
        if not listed.items:
            out(queue.ALL_CHECKED)
            return 2
        if listed.checked:
            out(f"already checked, not run: {'; '.join(listed.checked)}")
        n = len(listed.items)
        if n > 1:
            out(f"task list: {n} tasks" + (" (keep going if one fails)" if listed.keep_going else ""))

        prev_brain: list[Brain | None] = [None]

        async def run_one(i: int, text: str) -> str:
            b = brain if i == 0 else new_brain()
            if monitor is not None:
                b.user_idle = monitor.idle_for
            if prev_brain[0] is not None:
                b.carry_sends(prev_brain[0])
            active_brain[0] = b
            prev_brain[0] = b
            request = None

            def register() -> None:
                nonlocal request
                request = tasks.add(text, activate=True)
                b.note_task_id = request.id
                out(f"task {i + 1}/{n}: {text}" if n > 1 else f"task: {text}")

            b.typed_task = not (args.voice or args.voice_file)
            res = await b.run(text, under_lock=register)
            results.append(res)
            assert request is not None
            if res.status == "done" and (record := tasks.get(request.id)) and record.status != "done":
                tasks.done(request.id)
            if n > 1:
                _print_result(out, res)
            return "done" if res.status == "unverified" and not live else res.status

        ended = await queue.run_list(listed, run_one, stopped=lambda: killswitch.stopped)
        result = results[-1] if results else RunResult("stopped", summary=killswitch.reason or "stopped")
    except KeyboardInterrupt:
        killswitch.trigger("Ctrl+C")
        raise
    finally:
        console_exit.release()
        console_exit.close()
        capturer.stop()
        if monitor:
            monitor.stop()
        if voice_task:
            voice_task.cancel()
        await aclose_all()

    if n > 1:
        out(queue.report(ended, n))
    else:
        _print_result(out, result)
    print(
        "\nPer-action clocks (ms): obs=observation net=transport inf=inference line=writing the line "
        "disp=dispatch app=app response fb=feedback"
    )
    print(timing_table([t for r in results for t in r.timings]))
    cs = capturer.stats
    print(
        f"\ncapture: {cs['grabs']} grabs, {cs['kept']} kept by change gate, last grab {cs['grab_ms']} ms, "
        f"encode {cs['encode_ms']} ms" + (f", errors {cs['errors']} ({capturer.last_error})" if cs["errors"] else "")
    )
    print(f"log: {tele.path}")
    tele.close()
    tasks.close()
    ok = {"done", "asked", "max_turns"} | ({"unverified"} if not live else set())  # dry-run cannot verify
    if n > 1:
        return 0 if not ended.not_run and all(r.status in ok for r in results) else 1
    return 0 if result.status in ok else 1


def _task_texts(args) -> list[str]:
    """`--text` once per task (a task list), or one text."""
    text = getattr(args, "text", None)
    texts = text if isinstance(text, list) else [text] if text else []
    return [t for t in texts if t and t.strip()]


def _print_result(out, result) -> None:
    if result.status == "unverified":
        out(
            f"result: unverified after {result.turns} turn(s), {result.commands} command(s); "
            f"model claimed: {result.summary}"
        )
        out(f"  why: {result.error}")
    else:
        out(
            f"result: {result.status} after {result.turns} turn(s), {result.commands} command(s)"
            + (f": {result.summary}" if result.summary else "")
            + (f" [{result.error}]" if result.error else "")
        )


class _TextAction(argparse.Action):
    """`--text`: one task is the text as given (a str, as before); given again,
    the tasks of a task list (a list, in order)."""

    def __call__(self, parser, namespace, values, option_string=None):
        before = getattr(namespace, self.dest, None)
        if before is None:
            setattr(namespace, self.dest, values)
        elif isinstance(before, list):
            before.append(values)
        else:
            setattr(namespace, self.dest, [before, values])


async def _voice_start(args, cfg: Config, decider, brain, out):
    """Start the voice pipeline; return the first utterance addressed to us
    (possibly a partial, before the user finished speaking)."""
    from .audio import VoicePipeline, make_stt, mic_chunks, wav_chunks
    from .audio.stt import missing_key
    from .audio.voice import TranscriptionFailed, VoiceDecisionFailed
    from .audio.early import early_enabled

    try:
        stt = make_stt(cfg.stt, cfg)
    except ValueError as exc:  # unknown spec, or a local STT URL that is not loopback
        raise SystemExit(f"speech-to-text: {exc}") from None
    if missing_key(stt):
        # Listening without a key turns every utterance into a failure that a
        # live microphone never reports: refuse before recording anything.
        vendor = split_spec(stt.name)[0]
        key_vendor = _key_vendor(stt.name) or vendor
        raise SystemExit(
            f"No key for speech to text {stt.name}, so nothing was recorded. Set "
            f"{KEY_ENV_FOR.get(key_vendor, 'an API key for ' + vendor)}, pick another --stt, or run freefall doctor."
        )
    first: asyncio.Future = asyncio.get_running_loop().create_future()

    def on_intent(text: str) -> None:
        out(f"voice intent: {text!r}")
        brain.task_from_partial = True
        if not first.done():
            first.set_result(text)

    def on_final(text: str) -> None:
        out(f"voice final: {text!r}")
        brain.add_utterance(text)

    pipe = VoicePipeline(
        stt,
        decider,
        partial_every_s=cfg.partial_every_s,
        on_intent=on_intent,
        on_final=on_final,
        early=early_enabled(cfg),
    )
    source = wav_chunks(args.voice_file, realtime=True) if args.voice_file else mic_chunks()
    out(f"voice: {'file ' + args.voice_file if args.voice_file else 'microphone'} -> VAD -> {stt.name}")

    async def mic_with_feedback():
        # A microphone has no end of file. Report each kind of final failure
        # once while waiting for the first request, then let the user retry.
        warned_stt = warned_decision = False
        async for chunk in source:
            yield chunk
            if first.done():
                continue
            if not warned_stt and pipe.stt_failures:
                out(f"speech-to-text failed ({pipe.stt_failures[-1]}). Check --stt. Still listening.")
                warned_stt = True
            if not warned_decision and pipe.had_final_decision_failure:
                out(
                    "voice decision failed. Freefall could not tell if you were addressing it. "
                    "Check --decider. Still listening."
                )
                warned_decision = True

    async def run_pipe() -> None:
        try:
            async with aclosing(source):
                await pipe.run(source if args.voice_file else mic_with_feedback())
        except asyncio.CancelledError:
            first.cancel()
            raise
        except Exception as exc:
            if not first.done():
                first.set_exception(exc)
            elif not first.cancelled():
                out(f"voice input stopped: {exc}")
        else:
            if not first.done():
                if pipe.stt_failures:
                    # Speech was heard and could not be transcribed: not the
                    # same as silence (public issue #166).
                    n, reasons = len(pipe.stt_failures), ", ".join(dict.fromkeys(pipe.stt_failures))
                    first.set_exception(
                        TranscriptionFailed(
                            f"{stt.name} could not transcribe {n} utterance{'s' if n > 1 else ''} ({reasons})"
                        )
                    )
                elif pipe.had_final_decision_failure:
                    first.set_exception(VoiceDecisionFailed())
                else:
                    first.set_result(None)

    worker = asyncio.create_task(run_pipe())
    brain._voice_task = worker  # type: ignore[attr-defined]
    try:
        return await first
    except asyncio.CancelledError:
        worker.cancel()
        await asyncio.gather(worker, return_exceptions=True)
        raise


def cmd_run(args) -> int:
    cfg = _config_from_args(args)
    if args.voice or args.voice_file:
        from .audio import local_speech

        if local_speech.is_local(cfg.stt) and (why := local_speech.problem(cfg.stt)):
            print(f"error: {why}", file=sys.stderr)
            return 2
    if args.live:
        if split_spec(cfg.provider)[0] == "fake":
            print(
                f"refusing --live: {cfg.provider} is a scripted model that does not look at the screen, "
                "so it runs in dry-run only. Pick a real model for --live."
            )
            return 2
        if sys.platform == "win32" and args.no_tap:
            print("Windows live input requires the Esc and user-input hooks. Remove --no-tap.")
            return 2
    # Before the live confirmation and before capture starts.
    if not (args.voice or args.voice_file or _task_texts(args)):
        print("nothing to do: pass --text or --voice/--voice-file")
        return 2
    from .tasks.queue import MAX_ITEMS, from_texts

    texts = _task_texts(args)
    if len(texts) > MAX_ITEMS:
        print(f"a task list has at most {MAX_ITEMS} tasks; nothing was run")
        return 2
    if texts:
        try:
            from_texts(texts)
        except ValueError as exc:
            print(f"{exc}; nothing was run")
            return 2
    if args.live:
        cfg.dry_run = False
        if not args.yes_live:
            print("LIVE mode moves your mouse and types on this computer. Esc twice stops it.")
            from .safety.terminal import ask_line

            try:
                answer = ask_line("Type 'live' to continue: ")
            except EOFError:
                print("aborted: no terminal to type the confirmation in; use --yes-live to skip it")
                return 2
            except Exception as exc:  # the flush failed: never read keys typed earlier
                print(f"aborted: could not clear the keys typed before the prompt ({exc})")
                return 2
            if answer.strip() != "live":
                print("aborted")
                return 2
    from .safety.acting import AgentActing

    try:
        return asyncio.run(_run_async(args, cfg))
    except KeyboardInterrupt:
        print("\nstopped (Ctrl+C); held keys released")
        return 130
    except AgentActing as exc:
        print(f"refusing --live: {exc}", file=sys.stderr)
        return 2


# ---------------------------------------------------------------------- replay
def cmd_replay(args) -> int:
    from .brain import timing_table
    from .clock import ActionTiming
    from .telemetry import RunRecordError, iter_run

    def emit(text: str, *, file: TextIO = sys.stdout) -> None:
        # Redirected Windows streams may use a code page that can't represent the log.
        try:
            print(text, file=file)
        except UnicodeEncodeError:
            safe = text.encode(file.encoding, errors="backslashreplace").decode(file.encoding)
            print(safe, file=file)

    path = Path(args.run)
    if path.is_dir():
        latest = max(
            (entry for entry in path.glob("*.jsonl") if entry.is_file()),
            key=lambda entry: (entry.stat().st_mtime_ns, entry.name),
            default=None,
        )
        if latest is None:
            emit(f"no runs in {path}")
            return 1
        path = latest
    events = []
    incomplete = False
    try:
        for event in iter_run(path):
            events.append(event)
    except RunRecordError as exc:
        if not exc.unterminated or not events:
            emit(f"cannot replay {path}: {exc}", file=sys.stderr)
            return 1
        incomplete = True
        emit(
            f"warning: {path}: {exc} at the end of the log; showing complete records only",
            file=sys.stderr,
        )
    except OSError as exc:
        emit(f"cannot replay {path}: {exc.strerror}", file=sys.stderr)
        return 1
    timings = []
    emit(f"replay {path}")
    for ev in events:
        kind = ev["type"]
        if kind == "session":
            emit(f"session: provider={ev.get('provider')} decider={ev.get('decider')} live={ev.get('live')}")
        elif kind == "turn":
            emit(f"[{ev['t']:7.3f}] turn {ev['turn']} frame #{ev['frame_seq']}")
        elif kind == "turn_done":
            for line in (ev.get("text") or "").splitlines():
                if line.strip():
                    emit(f"           | {line}")
        elif kind == "timing":
            fields = {k: ev.get(k) for k in ActionTiming.__dataclass_fields__}
            timings.append(ActionTiming(**fields))
        elif kind == "run_done":
            emit(f"[{ev['t']:7.3f}] {ev['status']}: {ev.get('summary', '')}")
    if timings:
        emit("\n" + timing_table(timings))
    return 1 if incomplete else 0


# ----------------------------------------------------------------------- bench
def cmd_bench(args) -> int:
    if args.target == "live" and sys.platform == "win32":
        print("bench live requires the macOS app", file=sys.stderr)
        return 2
    if args.target == "live":
        from .bench_live import bench_live

        cfg = _config_from_args(args)
        try:
            return asyncio.run(bench_live(args, cfg))
        except KeyboardInterrupt:
            return 130
    from .capture.backends import make_backend
    from .capture.displays import pick_display
    from .capture.gate import encode_jpeg

    cfg = _config_from_args(args)
    try:
        display = pick_display(cfg.display)
        backend = make_backend(args.capture_backend, cfg.exclude_bundle_ids)
    except Exception as exc:
        print(f"capture unavailable: {exc}", file=sys.stderr)
        return 2
    grabs, encs, sizes = [], [], []
    for _ in range(args.n):
        t0 = time.perf_counter()
        img = backend.grab(display, cfg.max_edge)
        t1 = time.perf_counter()
        jpeg = encode_jpeg(img, cfg.jpeg_quality)
        t2 = time.perf_counter()
        grabs.append((t1 - t0) * 1000)
        encs.append((t2 - t1) * 1000)
        sizes.append(len(jpeg))
    med = lambda xs: sorted(xs)[len(xs) // 2]  # noqa: E731
    print(
        f"capture {backend.name}: {img.width}x{img.height}, grab median {med(grabs):.1f} ms, "
        f"jpeg q{cfg.jpeg_quality} median {med(encs):.1f} ms, {med(sizes) // 1024} KB"
    )
    if args.provider:
        for _ in range(args.provider_n):
            _, message = asyncio.run(_ping(args.provider, cfg))
            print(f"{args.provider}: {message}")
    return 0


# ---------------------------------------------------------------------- models
def cmd_models(args) -> int:
    """Public model list of OpenRouter or Vercel AI Gateway, no key sent."""
    from . import catalog

    cfg = _config_from_args(args)
    try:
        cat = catalog.load(args.catalog_vendor, cfg, refresh=args.refresh)
    except (catalog.CatalogError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    models = cat.filtered(vision=args.vision, tools=args.tools)
    if args.json:
        print(json.dumps(catalog.to_json(cat, models), indent=1))
        return 0
    wants = " and ".join(w for w, on in (("take images", args.vision), ("call tools", args.tools)) if on)
    print(
        f"{cat.vendor} models{' that ' + wants if wants else ''}: {len(models)} of {len(cat.models)} "
        f"(catalog from {cat.date}, {cat.source})"
    )
    for m in models:
        mark = "  tested with Freefall" if m.tested else ""
        caps = ",".join(c for c, on in (("images", m.vision), ("tools", m.tools)) if on) or "-"
        print(f"  {cat.vendor}:{m.id:<48} {caps:<13}{mark}")
    if not args.vision or not args.tools:
        print(f"Freefall needs both: freefall models --provider {cat.vendor} --vision --tools")
    return 0


# ------------------------------------------------------------------------ main
STT_LANGUAGE_HELP = (
    "spoken language as an ISO 639-1 code (es, fr, de, pt-BR, ar, hi, zh, ja, ko, ru ...) "
    "or auto (default): sent to speech-to-text and named in the planner prompt"
)


class _ExactArgs(argparse.ArgumentParser):
    """No flag abbreviations: `--yes` is not `--yes-live` and `--no-c` is not
    `--no-confirm` (public #63: a shortened flag could turn a run's checks off
    past a rule that looks for the full name). Subcommands inherit it, since
    argparse builds them from the parent's class."""

    def __init__(self, *args, **kwargs):
        kwargs.setdefault("allow_abbrev", False)
        super().__init__(*args, **kwargs)


def build_parser() -> argparse.ArgumentParser:
    p = _ExactArgs(
        prog="freefall",
        description="Voice-and-screen computer-use agent for macOS and Windows",
    )
    p.add_argument("--version", action="version", version=f"freefall {__version__}")
    sub = p.add_subparsers(dest="cmd", required=True)

    def common(sp):
        sp.add_argument("--config", help="TOML config path")
        sp.add_argument(
            "--key-env",
            action="append",
            metavar="VENDOR=ENV",
            help="read VENDOR's key from env var ENV (e.g. anthropic=MY_CLAUDE_KEY)",
        )
        sp.add_argument("--display", type=int, help="0 = display under cursor (default), N = Nth display")
        sp.add_argument(
            "--exclude-app", action="append", metavar="BUNDLE_ID", help="hide an app from capture (macOS only)"
        )
        sp.add_argument("--capture-backend", default="auto", choices=["auto", "sck", "mss"])

    r = sub.add_parser("run", help="run the agent loop")
    common(r)
    r.add_argument(
        "--provider", "--model", dest="provider", help="vendor:model, e.g. openrouter:google/gemini-3.1-flash-lite"
    )
    r.add_argument("--escalate-model", help="stronger vendor:model to escalate to when stuck")
    r.add_argument("--planner-tools", choices=("off", "auto", "on"), help="native batch planner tools")
    r.add_argument("--decider", help="local | openai:gpt-6-luna | structured:<provider> | jev | nemotron")
    r.add_argument("--text", action=_TextAction, help="task text (repeat for a task list)")
    r.add_argument("--voice", action="store_true", help="listen on the microphone")
    r.add_argument("--voice-file", help="use a 16-bit WAV file as the microphone")
    r.add_argument(
        "--stt",
        help="speech-to-text spec, e.g. openai:gpt-4o-mini-transcribe, deepseek:asr, or parakeet:v3 or "
        f"whisper-local to keep the audio on {THIS_COMPUTER} (setup: the README section Voice that stays on your Mac)",
    )
    r.add_argument("--stt-language", metavar="CODE", help=STT_LANGUAGE_HELP)
    mode = r.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", default=True, help="print commands, inject nothing (default)")
    mode.add_argument("--live", action="store_true", help="inject real input")
    r.add_argument("--yes-live", action="store_true", help="skip the interactive live-mode confirmation")
    r.add_argument("--max-turns", type=int, help="turn limit (default: 10 with --live, 6 in dry-run)")
    r.add_argument("--fps", type=float)
    r.add_argument("--runs-dir")
    r.add_argument("--no-tap", action="store_true", help="disable the input monitor (dry-run only on Windows)")
    r.add_argument(
        "--no-confirm", action="store_true", help="never ask before sending, deleting, paying or entering credentials"
    )
    r.add_argument("--quiet", action="store_true", help="hide mapped OS events")
    r.set_defaults(func=cmd_run)

    d = sub.add_parser("doctor", help="check permissions, keys and providers")
    common(d)
    d.add_argument("--ping", action="store_true", help="send a tiny request to each provider with a key")
    d.add_argument("--ping-spec", action="append", help="provider spec to ping (repeatable)")
    d.add_argument("--stt", help="check this speech-to-text spec instead of the configured one (e.g. whisper-local)")
    d.add_argument("--stt-language", metavar="CODE", help=STT_LANGUAGE_HELP)
    d.set_defaults(func=cmd_doctor)

    m = sub.add_parser("models", help="list a provider's public models (OpenRouter, Vercel AI Gateway); no key is sent")
    m.add_argument("--config", help="TOML config path")
    m.add_argument("--provider", dest="catalog_vendor", required=True, choices=["openrouter", "vercel"])
    m.add_argument("--vision", action="store_true", help="only models that take images")
    m.add_argument("--tools", action="store_true", help="only models that call tools")
    m.add_argument("--json", action="store_true", help="machine-readable output (for the app's model picker)")
    m.add_argument("--refresh", action="store_true", help="fetch now instead of using the cache (24 h)")
    m.set_defaults(func=cmd_models)

    rp = sub.add_parser("replay", help="print a recorded run (JSONL) with its timing table")
    rp.add_argument("run", nargs="?", default="runs", help="run file or runs/ directory (latest)")
    rp.set_defaults(func=cmd_replay)

    b = sub.add_parser("bench", help="measure capture and provider latency, or Live mode vs the planner (bench live)")
    common(b)
    b.add_argument("target", nargs="?", default="capture", choices=["capture", "live"])
    b.add_argument("-n", type=int, default=10)
    b.add_argument("--provider", help="also ping this provider")
    b.add_argument("--provider-n", type=int, default=3)
    lb = b.add_argument_group("bench live (FixtureApp, background mode, scripted WAV request)")
    lb.add_argument("--runs", type=int, default=10)
    lb.add_argument("--modes", default="live,planner", help="comma list: live, planner")
    lb.add_argument(
        "--clients",
        default="headless",
        help="comma list: headless, overlay (the client with the companion overlay the app shows)",
    )
    lb.add_argument("--live-provider", default="gemini-live:gemini-4-live")
    lb.add_argument(
        "--planner", default="gemini-computer-use:gemini-3.5-flash-lite", help="provider for the planner loop"
    )
    lb.add_argument("--decider", help="decider for the safety gate and check (default from config)")
    lb.add_argument("--stt", help="speech-to-text for the planner path")
    lb.add_argument("--freefall", help="path to the native client (default app/build/freefall-client)")
    lb.add_argument("--fixture", help="path to FixtureApp.app (default app/build/FixtureApp.app)")
    lb.add_argument("--wav", help="request WAV (16-bit mono); default: generated with `say`")
    lb.add_argument("--timeout", type=float, default=40.0, help="seconds per run")
    lb.add_argument("--pause", type=float, default=2.0, help="seconds between runs")
    lb.add_argument("--out-dir", help="logs and results.json (default: a temp dir)")
    lb.add_argument("--json", help="also copy results.json here")
    b.set_defaults(func=cmd_bench)
    serve = sub.add_parser("serve", help="listen for v1 app sessions")
    serve.add_argument("--host", default="127.0.0.1")
    serve.add_argument("--port", type=int, default=8765)
    for key in ("provider", "decider", "stt", "config"):
        serve.add_argument("--" + key)
    serve.add_argument("--stt-language", metavar="CODE", help=STT_LANGUAGE_HELP)
    serve.add_argument("--runs-dir", help="write a JSONL timing log per app session here (local only)")
    serve.add_argument("--pointer", help="pointer lane for `point` lines: dexter or dexter:ws://host:port/ws")
    serve.add_argument(
        "--owner-token-stdin",
        action="store_true",
        help="read the launch owner token as one line from stdin instead of the environment",
    )
    serve.set_defaults(func=cmd_serve)
    from .audio import local_speech as _local_speech

    speech = sub.add_parser(
        "speech-model", help="on-device speech-to-text: download, import, check, test or remove the model"
    )
    speech.add_argument("action", choices=["install", "import", "status", "remove", "transcribe"])
    speech.add_argument(
        "model",
        nargs="?",
        default=_local_speech.DEFAULT,
        choices=[*_local_speech.MODELS, *_local_speech.ALIASES],
    )
    speech.add_argument(
        "--from",
        dest="source",
        metavar="PATH",
        help="local folder or .zip archive (for `import`), or PCM16 WAV file (for `transcribe`)",
    )
    speech.add_argument(
        "--stt",
        help="speech-to-text spec for `transcribe` (default: configured stt)",
    )
    speech.add_argument("--config", help="TOML config path (for `transcribe`)")
    speech.add_argument(
        "--all-runtimes",
        action="store_true",
        help="include isolated Qwen3-ASR model/runtime status even when the brain Python lacks local-stt wheels",
    )
    speech.set_defaults(func=cmd_speech_model)
    from .point import local_grounding as _local_grounding

    grounding = sub.add_parser(
        "grounding-model", help="on-device GUI grounding models: download, import, check or remove"
    )
    grounding.add_argument("action", choices=["install", "import", "status", "remove"])
    grounding.add_argument(
        "model",
        nargs="?",
        default=_local_grounding.DEFAULT,
        choices=[*_local_grounding.MODELS, *_local_grounding.ALIASES],
    )
    grounding.add_argument(
        "--from",
        dest="source",
        metavar="PATH",
        help="local folder containing a .gguf model and mmproj .gguf (for `import`)",
    )
    grounding.set_defaults(func=cmd_grounding_model)
    mcp = sub.add_parser("mcp", help="expose local brain tools over stdio or HTTP")
    mcp.add_argument("--http", metavar="127.0.0.1:8766")
    mcp.set_defaults(func=cmd_mcp)
    from .update import add_parser as add_update_parser

    add_update_parser(sub)  # freefall update check|download (design: src/freefall/update.py)

    notes = sub.add_parser("notes", help="per-app notes: instructions the model follows in one app only")
    notes.add_argument("--config", help="TOML config path")
    notes.add_argument("--json", action="store_true", help="one JSON object (Freefall.app reads it)")
    nsub = notes.add_subparsers(dest="notes_cmd")
    nsub.add_parser("list", help="show every app's notes (the default)")
    na = nsub.add_parser("add", help='add a note for an app: freefall notes add Mail "Sign emails with Best, Sam"')
    na.add_argument("app")
    na.add_argument("text")
    nr = nsub.add_parser("remove", help="forget every note for an app")
    nr.add_argument("app")
    nsub.add_parser("clear", help="forget all notes for all apps")
    notes.set_defaults(func=cmd_notes)

    vocab = sub.add_parser("vocab", help="custom speech vocabulary / accent normalization rules")
    vocab.add_argument("--config", help="TOML config path")
    vocab.add_argument("--json", action="store_true", help="machine-readable JSON output")
    vsub = vocab.add_subparsers(dest="vocab_cmd")
    vsub.add_parser("list", help="show custom vocabulary rules (the default)")
    va = vsub.add_parser("add", help='add a rule: freefall vocab add "误识别" "目标词"')
    va.add_argument("spoken")
    va.add_argument("target")
    vr = vsub.add_parser("remove", help="remove one rule by spoken phrase")
    vr.add_argument("spoken")
    vsub.add_parser("clear", help="clear all custom vocabulary rules")
    vocab.set_defaults(func=cmd_vocab)
    return p


def _running_apps() -> list[tuple[str, str]]:
    """(bundle file name, name macOS shows) for each running app; empty off
    macOS or without AppKit."""
    if sys.platform != "darwin":
        return []
    try:
        from AppKit import NSWorkspace
    except Exception:
        return []
    out = []
    for running in NSWorkspace.sharedWorkspace().runningApplications():
        shown, url = running.localizedName(), running.bundleURL()
        if shown and url is not None:
            out.append((str(url.lastPathComponent()), str(shown)))
    return out


def cmd_notes(args) -> int:
    from .app_notes import MAX_APPS, MAX_CHARS, MAX_LINES, AppNotes, AppNotesError, shown_name_hint

    try:
        cfg = _config_from_args(args)
    except ConfigError as exc:
        if not getattr(args, "json", False):
            raise
        # Freefall.app shows this line in Settings instead of a silent failure.
        message = f"The brain's config file has an error, so notes cannot be read or changed until it is fixed: {exc}"
        print(json.dumps({"ok": False, "error": message, "app": None, "apps": {}, "enabled": True}))
        return 2
    store = AppNotes.in_data_dir(cfg.data_dir)
    if getattr(args, "json", False):
        return _notes_json(args, cfg, store)
    try:
        match args.notes_cmd or "list":
            case "add":
                app, lines = store.add(args.app, args.text)
                print(f"{app}: {len(lines)} of {MAX_LINES} notes")
                if shown := shown_name_hint(app, _running_apps()):
                    print(
                        f'note: macOS shows this app as "{shown}" here, and notes are matched by that name, '
                        f'so these will not be used. Add them under it: freefall notes add "{shown}" "..."',
                        file=sys.stderr,
                    )
            case "remove":
                app = store.remove(args.app)
                if app is None:
                    print(f"no notes for {args.app.strip()}")
                    return 1
                print(f"removed the notes for {app}")
            case "clear":
                store.clear()
                print("removed all app notes")
            case _:
                notes = store.all()
                if not notes:
                    print('no app notes yet: freefall notes add <App> "<note>"')
                for app, lines in notes.items():
                    print(f"{app}:")
                    for line in lines:
                        print(f"  - {line}")
                print(
                    f"(up to {MAX_APPS} apps, {MAX_LINES} notes each, {MAX_CHARS} characters per note; "
                    f"stored in {store.path})"
                )
                if not cfg.app_notes:
                    print("note: app_notes is off in the config, so these are not sent to the model")
    except AppNotesError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    return 0


def _notes_json(args, cfg, store) -> int:
    """One JSON object for Freefall.app (Settings > Privacy): the outcome, the
    app name the notes are stored under, every app's notes, and whether notes
    are sent at all. Exit 0 when the action worked. ASCII only (\\u escapes,
    which Swift decodes): the output survives any locale's stdout encoding."""
    from .app_notes import AppNotesError

    out = {"ok": True, "error": None, "app": None, "apps": {}, "enabled": bool(cfg.app_notes)}
    try:
        match args.notes_cmd or "list":
            case "add":
                out["app"], _ = store.add(args.app, args.text)
            case "remove":
                out["app"] = store.remove(args.app)
                if out["app"] is None:
                    out.update(ok=False, error=f"no notes for {args.app.strip()}")
            case "clear":
                store.clear()
    except AppNotesError as exc:
        out.update(ok=False, error=str(exc))
    try:
        out["apps"] = store.all()  # what is stored now, also after a refused change
    except AppNotesError as exc:
        out.update(ok=False, error=out["error"] or str(exc))
    print(json.dumps(out, ensure_ascii=True))
    return 0 if out["ok"] else 1


def serve_notes(cfg: Config) -> list[str]:
    """Adjust cfg for an unattended brain and say what changed, in plain words."""
    notes = []
    if not _vendor_has_key(cfg, cfg.decider):
        notes.append(f"safety checker {cfg.decider} has no key, using the offline 'local' checker")
        cfg.decider = "local"
    if (
        not _stt_has_valid_key(cfg)
        and split_spec(cfg.stt)[0] == "openai"
        and not cfg.has_stt_base_url_override()
        and _key_vendor(cfg.provider) == "deepseek"
        and _vendor_has_key(cfg, cfg.provider)
    ):
        # Only when DeepSeek is the planner: it already gets the screen, so
        # voice never goes to a company the app did not name.
        notes.append(f"speech-to-text {cfg.stt} has no key, using deepseek:asr")
        cfg.stt = "deepseek:asr"
    if (
        cfg.provider == ARK_SEED
        and _vendor_has_key(cfg, cfg.provider)
        and "stt" not in cfg.named
        and cfg.stt == Config().stt
        and not _stt_has_valid_key(cfg)
        and not cfg.has_stt_base_url_override()
    ):
        # Only this Seed model has been checked for audio input. Never infer
        # that an arbitrary Ark endpoint accepts voice from its API key alone.
        notes.append(f"speech-to-text {cfg.stt} has no key, using {cfg.provider}")
        cfg.stt = cfg.provider
    from_app = os.environ.get(APP_KEYS_ENV)
    key_vendor = _key_vendor(cfg.provider)
    key_error: str | None = None
    if key_vendor is not None:
        try:
            cfg.api_key(key_vendor)
        except ValueError as exc:
            key_error = str(exc)
    if key_error is not None:
        notes.append(f"model {cfg.provider} key is invalid ({key_error}): re-enter it in Settings > Models")
    elif not _vendor_has_key(cfg, cfg.provider):
        env = KEY_ENV_FOR.get(key_vendor or "", f"a {key_vendor} key")
        if from_app is not None:
            notes.append(
                f"model {cfg.provider} needs {env}, which is not saved in Freefall.app: tasks will fail "
                "until you paste it in Settings > Models or pick another model"
            )
        else:
            notes.append(
                f"model {cfg.provider} needs {env}, which is not set: tasks will fail until you export "
                f"{env}=... before starting this brain, or pick another model. Keys saved in "
                "Freefall.app reach only the brain the app starts"
            )
    elif key_vendor is not None:
        src = cfg.api_key_source(key_vendor)
        supplied = set(filter(None, (from_app or "").split(",")))
        where = "from Freefall.app (Keychain)" if src in supplied else "from this environment"
        notes.append(f"model {cfg.provider} uses {src}, {where}")
    from .audio.stt import LOCAL_VENDOR, WINDOWS_VENDOR, LocalURLError, is_local, language_name, loopback_url

    if split_spec(cfg.stt)[0] == LOCAL_VENDOR:
        try:
            notes.append(
                f"speech-to-text {cfg.stt} at {loopback_url(cfg.base_url_unchecked(LOCAL_VENDOR))}: "
                f"audio stays on {THIS_COMPUTER}"
            )
        except LocalURLError as exc:
            notes.append(f"speech-to-text {cfg.stt} is refused: {exc}")
    elif split_spec(cfg.stt)[0] == WINDOWS_VENDOR:
        notes.append(f"speech-to-text {cfg.stt}: Windows built-in offline recognition, audio stays on {THIS_COMPUTER}")
    elif (
        split_spec(cfg.stt)[0] != "fake"
        and not is_local(cfg.stt)
        and (cfg.has_stt_base_url_override() or bool((os.environ.get("FREEFALL_STT_API_KEY") or "").strip()))
    ):
        stt_vendor = split_spec(cfg.stt)[0]
        url_vendor = "qwen" if stt_vendor == "dashscope" else ("ark" if stt_vendor == "doubao" else stt_vendor)
        try:
            target = redact.redact(cfg.stt_base_url_for(url_vendor) or stt_vendor)
            key_note = (
                ", with dedicated FREEFALL_STT_API_KEY"
                if (os.environ.get("FREEFALL_STT_API_KEY") or "").strip()
                else ""
            )
            notes.append(f"speech-to-text {cfg.stt} at {target}{key_note}")
        except ValueError as exc:
            notes.append(f"speech-to-text {cfg.stt} URL is refused: {exc}")
    if cfg.stt_language:
        notes.append(f"spoken language: {language_name(cfg.stt_language)} ({cfg.stt_language})")
    return notes


def interpreter_line(executable: str | None = None, prefix: str | None = None, base_prefix: str | None = None) -> str:
    """One startup line naming the Python that runs this brain, so a log shows
    whether the app used its bundled runtime, a venv, or another Python."""
    import platform

    exe = executable or sys.executable
    prefix = prefix or sys.prefix
    base_prefix = base_prefix or sys.base_prefix
    p = Path(prefix)
    if (
        prefix == base_prefix
        and p.name == "python"
        and p.parent.name == "brain"
        and (p.parent.parent / "freefall-brain.cmd").is_file()
    ):
        # The Windows MSI: <install dir>\brain\python, next to freefall-brain.cmd.
        # Checked before Freefall.app so an MSI that also ships brain/manifest.json
        # is still reported as the Windows MSI rather than Freefall.app.
        origin = "bundled in the Freefall MSI"
    elif p.name == "python" and p.parent.name == "brain" and (p.parent / "manifest.json").exists():
        origin = "bundled in Freefall.app"
    elif prefix != base_prefix:
        origin = f"venv {prefix}"
    else:
        origin = "not bundled"
    return f"brain python: {exe} (Python {platform.python_version()}, {origin})"


def exit_with_app(stdin=None, on_eof=None) -> None:
    """Freefall.app keeps our stdin open; when the app goes away (even a crash
    or force quit) stdin closes and the brain it started exits with it, so a
    stale brain with old keys never outlives the app."""
    import _thread
    import signal
    import threading

    stream = stdin or sys.stdin.buffer

    def watch():
        try:
            while stream.read(4096):
                pass
        except (OSError, ValueError):
            pass
        if on_eof is not None:
            try:
                on_eof()
            except Exception:
                pass
            return
        # Like Ctrl+C, so serve's cleanup deletes the control endpoint: on
        # Windows SIGTERM is TerminateProcess and leaves control-<port>.json.
        _thread.interrupt_main()
        time.sleep(5)  # still here: a stuck brain must not outlive the app
        os.kill(os.getpid(), signal.SIGTERM)

    threading.Thread(target=watch, name="exit-with-app", daemon=True).start()


def cmd_serve(args):
    from .server import serve, take_owner_token

    try:
        owner_token = take_owner_token(from_stdin=bool(getattr(args, "owner_token_stdin", False)))
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    cfg = _config_from_args(args)
    if getattr(args, "runs_dir", None):
        cfg.log_sessions = True
    print(interpreter_line(), flush=True)
    for note in serve_notes(cfg):
        print(f"note: {note}", flush=True)
    from .audio import local_speech

    if local_speech.is_local(cfg.stt):
        local_speech.preload(
            cfg.stt, on_problem=lambda why: print(f"note: push to talk will not work yet. {why}", flush=True)
        )
    if cfg.pointer and cfg.pointer.strip().lower() not in ("off", "none"):
        from .point import PointerError, grounding_spec, local_grounding, pointer_url

        pv, _ = split_spec(cfg.pointer)
        if pv == "grounding":
            try:
                target = grounding_spec(cfg.pointer, cfg)
                tv, tm = split_spec(target)
                if tv == "local":
                    if not local_grounding.installed(tm):
                        print(
                            f"note: local grounding model {tm} is not downloaded yet; continuing with main model.",
                            flush=True,
                        )
                    elif not local_grounding.runtime_available():
                        print(
                            f"note: llama-server runtime missing for {tm}; continuing with main model.",
                            flush=True,
                        )
                    else:
                        print(f"pointer lane: grounding:local:{tm} (preloading llama-server in background)", flush=True)

                        def _preload_grounding(model_id: str) -> None:
                            try:
                                url = local_grounding.ensure_server_running(model_id)
                                print(f"pointer lane: local grounding {model_id} ready at {url}", flush=True)
                            except Exception as exc:
                                print(
                                    f"note: local grounding {model_id} failed to preload ({exc}); main model stays active.",
                                    flush=True,
                                )

                        threading.Thread(
                            target=_preload_grounding,
                            args=(tm,),
                            name="grounding-preload",
                            daemon=True,
                        ).start()
                else:
                    print(f"pointer lane: grounding:{target}", flush=True)
            except PointerError as exc:
                print(f"note: pointer lane disabled ({exc}); continuing with main model.", flush=True)
        else:
            try:
                print(
                    f"pointer lane: {cfg.pointer} at {pointer_url(cfg.pointer, cfg)} "
                    "(used only by clients with a target app)",
                    flush=True,
                )
            except PointerError as exc:
                print(f"error: {exc}", file=sys.stderr)
                return 2

    def _announce_listening():
        print(
            f"brain listening on ws://{args.host}:{args.port}/v1/session (provider={cfg.provider} decider={cfg.decider})",
            flush=True,
        )

    async def serve_while_the_app_is_there():
        # Started with the loop running: cancel the main task immediately on EOF
        # (wakes POSIX kqueue/epoll selectors that _thread.interrupt_main alone
        # does not interrupt) so serve's cleanup runs cleanly and exits 0.
        loop = asyncio.get_running_loop()
        task = asyncio.current_task()
        if os.environ.get("FREEFALL_EXIT_WITH_APP") == "1":
            exit_with_app(on_eof=(lambda: loop.call_soon_threadsafe(task.cancel)) if task is not None else None)
        try:
            await serve(args.host, args.port, cfg, on_ready=_announce_listening, owner_token=owner_token)
        except asyncio.CancelledError:
            return

    # The watcher's interrupt is a KeyboardInterrupt that can land anywhere
    # below, the port-in-use handler included: the outer try catches it.
    try:
        try:
            asyncio.run(serve_while_the_app_is_there())
        except OSError as exc:
            # 48 on macOS, 98 on Linux; Windows sockets report WSAEADDRINUSE (10048).
            if exc.errno in (errno.EADDRINUSE, getattr(errno, "WSAEADDRINUSE", None)):
                check = f"netstat -ano | findstr :{args.port}" if sys.platform == "win32" else f"lsof -i :{args.port}"
                print(
                    f"error: port {args.port} is already in use. Another brain may be running "
                    f"(check with: {check}), or pass --port.",
                    file=sys.stderr,
                )
                return 2
            raise
    except KeyboardInterrupt:
        return 0
    finally:
        local_speech.unload()
        try:
            from .point import local_grounding

            local_grounding.stop_server()
        except Exception:
            pass
        try:
            from .capture import ocr_win

            ocr_win.unload()
        except Exception:
            pass


def cmd_grounding_model(args):
    """Short status/progress protocol read by the Windows/macOS app for local GUI grounding models."""
    import signal

    from .point import local_grounding

    if args.action == "status":
        for model_spec in local_grounding.MODELS:
            ready = local_grounding.installed(model_spec)
            print(model_spec, "ready" if ready else "missing", flush=True)
            if not ready:
                frac = local_grounding.partial_progress(model_spec)
                if frac > 0.0:
                    print(f"partial {model_spec} {max(0.01, frac):.2f}", flush=True)
        print(
            "llama-runtime",
            "ready" if local_grounding.runtime_available() else "missing",
            flush=True,
        )
        return 0

    try:
        spec = local_grounding.canonical_spec(args.model)
    except local_grounding.LocalGroundingError as exc:
        print(f"error {exc}", flush=True)
        return 1
    if args.action == "remove":
        try:
            local_grounding.remove(spec)
        except local_grounding.LocalGroundingError as exc:
            print(f"error {exc}", flush=True)
            return 1
        print("missing", flush=True)
        return 0

    if threading.current_thread() is threading.main_thread():
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
        if hasattr(signal, "SIGBREAK"):
            signal.signal(signal.SIGBREAK, lambda *_: sys.exit(143))

    shown = -1

    def progress(p: float) -> None:
        nonlocal shown
        if int(p * 100) > shown:
            shown = int(p * 100)
            print(f"progress {p:.2f}", flush=True)

    try:
        if args.action == "import":
            if not getattr(args, "source", None):
                raise local_grounding.LocalGroundingError("Provide --from PATH with a folder containing .gguf files.")
            local_grounding.import_model(spec, args.source, progress=progress)
        else:
            local_grounding.install(spec, progress=progress)
    except local_grounding.LocalGroundingError as exc:
        print(f"error {exc}", flush=True)
        if args.action == "install":
            frac = local_grounding.partial_progress(spec)
            if frac > 0.0:
                print(f"partial {spec} {max(0.01, frac):.2f}", flush=True)
        return 1
    print("ready", flush=True)
    return 0


def cmd_speech_model(args):
    """Short lines Freefall.app reads. status: "unavailable" (wrong Python), or
    "needs-runtime" if the local-stt extra is missing, then "<spec>
    ready|missing" per model. install: "progress 0.42" lines, then "ready"
    or "error <why>". The local-stt extra ships with the brain; nothing here
    installs Python packages."""
    import signal
    import threading

    from .audio import local_speech

    if args.action == "transcribe":
        return _cmd_speech_transcribe(args)

    spec = local_speech.canonical_spec(args.model)
    if args.action == "remove":
        try:
            local_speech.remove(spec)
        except local_speech.LocalSpeechError as exc:
            print(f"error {exc}", flush=True)
            return 1
        print("missing", flush=True)
        return 0
    runtime = local_speech.runtime_available()
    if args.action == "status":
        if not local_speech.python_supported():
            print("unavailable", flush=True)
            print(local_speech.UNSUPPORTED, file=sys.stderr)
            if not getattr(args, "all_runtimes", False):
                return 0
            # Qwen3-ASR runs in its own isolated Python 3.13 venv (`~/.freefall/qwen-asr-venv`),
            # so report its weight and runtime readiness even when the brain uses Python 3.14+.
            for model_spec in local_speech.MODELS:
                if not local_speech.is_qwen_asr(model_spec):
                    continue
                ready = local_speech.installed(model_spec)
                print(model_spec, "ready" if ready else "missing", flush=True)
                if not ready:
                    frac = local_speech.partial_progress(model_spec)
                    if frac > 0.0:
                        print(f"partial {model_spec} {max(0.01, frac):.2f}", flush=True)
            print(
                "qwen-asr-runtime",
                "ready" if local_speech.qwen_asr_runtime_available() else "missing",
                flush=True,
            )
            return 0
        if not runtime:
            print("needs-runtime", flush=True)
        for model_spec in local_speech.MODELS:
            if local_speech.is_qwen_asr(model_spec):
                ready = local_speech.installed(model_spec)
            else:
                ready = runtime and local_speech.installed(model_spec)
            print(model_spec, "ready" if ready else "missing", flush=True)
            if not ready and (runtime or local_speech.is_qwen_asr(model_spec)):
                frac = local_speech.partial_progress(model_spec)
                if frac > 0.0:
                    print(f"partial {model_spec} {max(0.01, frac):.2f}", flush=True)
        print(
            "qwen-asr-runtime",
            "ready" if local_speech.qwen_asr_runtime_available() else "missing",
            flush=True,
        )
        return 0
    # Cancel in the app is a SIGTERM (or SIGBREAK on Windows): exit cleanly so
    # install() flushes and preserves its `.resume` file while import_model()
    # cleans up temporary `.part` files.
    if threading.current_thread() is threading.main_thread():
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
        if hasattr(signal, "SIGBREAK"):
            signal.signal(signal.SIGBREAK, lambda *_: sys.exit(143))
    shown = -1

    def progress(p):
        nonlocal shown
        if int(p * 100) > shown:
            shown = int(p * 100)
            print(f"progress {p:.2f}", flush=True)

    try:
        if not local_speech.is_qwen_asr(spec):
            if not local_speech.python_supported():
                raise local_speech.LocalSpeechError(local_speech.UNSUPPORTED)
            if not runtime:
                raise local_speech.LocalSpeechError(local_speech.NO_RUNTIME)
        if args.action == "import":
            if not getattr(args, "source", None):
                raise local_speech.LocalSpeechError("Provide --from PATH with a local model folder or .zip archive.")
            local_speech.import_model(spec, args.source, progress)
        else:
            local_speech.install(spec, progress)
    except local_speech.LocalSpeechError as exc:
        print(f"error {exc}", flush=True)
        if args.action == "install":
            frac = local_speech.partial_progress(spec)
            if frac > 0.0:
                print(f"partial {spec} {max(0.01, frac):.2f}", flush=True)
        return 1
    print("ready", flush=True)
    return 0


def _try_brain_transcribe(
    pcm: bytes,
    rate: int,
    stt_spec: str,
    language: str,
    port: int,
) -> tuple[str, int] | None:
    """Reuse the running local brain's warm on-device speech model when available.

    Returns `(raw_text, elapsed_ms)` on success, or `None` to fall back to loading
    the model locally (when no brain is listening or it runs a different STT model).
    """
    import base64

    from .audio import local_speech
    from .server import socket_path

    if not local_speech.is_local(stt_spec):
        return None
    if len(pcm) > 24_000 * 2 * 30:
        return None

    async def _call() -> dict | None:
        try:
            path = socket_path(port)
        except OSError:
            return None
        conn = None
        if sys.platform == "win32":
            try:
                endpoint = json.loads(Path(path).read_text(encoding="utf-8"))
                ctl_port, token = int(endpoint["port"]), endpoint["token"]
                if not isinstance(token, str) or not (1 <= ctl_port <= 65535):
                    return None
                async with asyncio.timeout(1.5):
                    reader, writer = await asyncio.open_connection("127.0.0.1", ctl_port, limit=256 << 10)
                conn = (reader, writer, token)
            except (OSError, ValueError, KeyError, TypeError, TimeoutError):
                return None
        else:
            try:
                async with asyncio.timeout(1.5):
                    reader, writer = await asyncio.open_unix_connection(path, limit=256 << 10)
                conn = (reader, writer, None)
            except (OSError, TimeoutError):
                return None
        reader, writer, token = conn
        req: dict[str, object] = {
            "op": "transcribe_test",
            "audio_b64": base64.b64encode(pcm).decode("ascii"),
            "rate": rate,
            "stt": stt_spec,
            "language": language,
        }
        if token is not None:
            req["token"] = token
        try:
            writer.write((json.dumps(req) + "\n").encode("utf-8"))
            await writer.drain()
            async with asyncio.timeout(120.0):
                raw_line = await reader.readline()
            if not raw_line:
                return None
            resp = json.loads(raw_line)
            return resp if isinstance(resp, dict) else None
        except (OSError, ValueError, TimeoutError):
            return None
        finally:
            writer.close()

    resp = asyncio.run(_call())
    if not resp or resp.get("fallback"):
        return None
    val = resp.get("value")
    if isinstance(val, dict) and isinstance(val.get("text"), str):
        ms = val.get("ms")
        return val["text"], int(ms) if isinstance(ms, (int, float)) else 0
    err = resp.get("error")
    if isinstance(err, str) and err and err != "unauthorized":
        raise local_speech.LocalSpeechError(err)
    return None


def _cmd_speech_transcribe(args) -> int:
    """Transcribe a short local PCM16 WAV file without running any desktop action.

    Used by Settings > Voice's "Test mic" ("试音") button. Emits simple line-based
    status (`ms <N>`, then `text <words>`, `ignored <reason>`, or `error <why>`).
    """
    import wave

    from .audio.stt import make_stt
    from .audio.utterance import guard_transcript, heard_speech
    from .audio.vocab import apply_vocab, load_vocab

    wav_arg = getattr(args, "source", None)
    if not wav_arg:
        print("error Provide --from PATH pointing to a 16-bit PCM WAV recording.", flush=True)
        return 1
    wav_path = Path(wav_arg)
    if not wav_path.is_file():
        print("error Audio recording file was not found.", flush=True)
        return 1
    try:
        with wave.open(str(wav_path), "rb") as wf:
            channels = wf.getnchannels()
            width = wf.getsampwidth()
            rate = wf.getframerate()
            frames = wf.getnframes()
            if width != 2 or channels not in (1, 2) or not (8000 <= rate <= 96000):
                print("error Mic test requires a 16-bit PCM mono or stereo WAV recording.", flush=True)
                return 1
            max_frames = rate * 30
            if frames > max_frames:
                print("error Mic test recording is longer than 30 seconds.", flush=True)
                return 1
            raw_pcm = wf.readframes(min(frames, max_frames))
            if len(raw_pcm) > max_frames * channels * 2:
                print("error Mic test recording is longer than 30 seconds.", flush=True)
                return 1
    except (OSError, wave.Error) as exc:
        print(f"error Cannot read WAV file: {exc}", flush=True)
        return 1

    if channels == 2:
        # Downmix interleaved stereo PCM16LE to mono without extra dependencies.
        import struct

        samples = struct.unpack(f"<{len(raw_pcm) // 2}h", raw_pcm)
        mono = [((samples[i] + samples[i + 1]) // 2) for i in range(0, len(samples) - 1, 2)]
        pcm = struct.pack(f"<{len(mono)}h", *mono)
    else:
        pcm = raw_pcm

    if not pcm or not heard_speech(pcm, rate):
        print("ms 0", flush=True)
        print("ignored empty", flush=True)
        return 0

    try:
        cfg = _config_from_args(args)
        stt_spec = (getattr(args, "stt", None) or cfg.stt).strip()
        try:
            port = int(os.environ.get("FREEFALL_PORT", "8765") or "8765")
        except ValueError:
            port = 8765
        reused = _try_brain_transcribe(pcm, rate, stt_spec, cfg.stt_language, port)
        if reused is not None:
            raw_text, elapsed_ms = reused
        else:
            stt = make_stt(stt_spec, cfg)
            t0 = time.perf_counter()
            raw_text = asyncio.run(stt.transcribe(pcm, rate))
            elapsed_ms = max(0, round((time.perf_counter() - t0) * 1000))
    except Exception as exc:
        msg = " ".join(redact.redact(str(exc)).split())[:240]
        print(f"error {msg or type(exc).__name__}", flush=True)
        return 1

    cleaned, dropped = guard_transcript(raw_text)
    print(f"ms {elapsed_ms}", flush=True)
    if not cleaned:
        print(f"ignored {dropped or 'empty'}", flush=True)
        return 0
    normalized = apply_vocab(cleaned, load_vocab(cfg.data_dir))
    one_line = " ".join(normalized.split())
    print(f"text {one_line}", flush=True)
    return 0


def cmd_vocab(args) -> int:
    from .audio.vocab import DEFAULT_VOCAB, load_vocab, save_vocab, vocab_path

    cfg = _config_from_args(args)
    action = getattr(args, "vocab_cmd", None) or "list"
    rules = load_vocab(cfg.data_dir)
    if action == "add":
        spoken = " ".join(str(args.spoken).strip().split())
        target = " ".join(str(args.target).strip().split())
        if not spoken or not target:
            print("error: both spoken phrase and target phrase must be non-empty", file=sys.stderr)
            return 2
        rules[spoken] = target
        path = save_vocab(cfg.data_dir, rules)
        if getattr(args, "json", False):
            print(json.dumps({"ok": True, "path": str(path), "rules": rules}, ensure_ascii=True))
        else:
            print(f"added: {spoken} -> {target} ({len(rules)} custom rules)")
        return 0
    if action == "remove":
        spoken = " ".join(str(args.spoken).strip().split())
        removed = False
        for key in list(rules):
            if key.casefold() == spoken.casefold():
                del rules[key]
                removed = True
        if not removed:
            if getattr(args, "json", False):
                print(json.dumps({"ok": False, "error": f"no rule for {spoken!r}", "rules": rules}, ensure_ascii=True))
            else:
                print(f"no rule for {spoken}", file=sys.stderr)
            return 1
        path = save_vocab(cfg.data_dir, rules)
        if getattr(args, "json", False):
            print(json.dumps({"ok": True, "path": str(path), "rules": rules}, ensure_ascii=True))
        else:
            print(f"removed: {spoken}")
        return 0
    if action == "clear":
        path = save_vocab(cfg.data_dir, {})
        if getattr(args, "json", False):
            print(json.dumps({"ok": True, "path": str(path), "rules": {}}, ensure_ascii=True))
        else:
            print("cleared all custom vocabulary rules")
        return 0
    if getattr(args, "json", False):
        print(
            json.dumps(
                {
                    "ok": True,
                    "path": str(vocab_path(cfg.data_dir)),
                    "rules": rules,
                    "defaults": DEFAULT_VOCAB,
                },
                ensure_ascii=True,
            )
        )
        return 0
    if not rules:
        print(f"no custom rules yet ({vocab_path(cfg.data_dir)}); built-in defaults: {len(DEFAULT_VOCAB)}")
    else:
        for k, v in rules.items():
            print(f"  {k} -> {v}")
    return 0


def cmd_mcp(args):
    from .mcp import run

    run(args.http)


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return int(args.func(args) or 0)
    except ConfigError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


def entry() -> int:
    """The `freefall` command, `python -m freefall` and `-m freefall.cli` (the
    MSI and the Mac app start the brain that way). Redirected output on
    Windows uses the ANSI code page (cp1252 and the like): a character it lacks
    (a path, a note, a model name) is written as an escape such as \\u4e2d
    instead of stopping the command. main() leaves a caller's streams as they are."""
    for stream in (sys.stdout, sys.stderr):
        if isinstance(stream, io.TextIOWrapper):
            stream.reconfigure(errors="backslashreplace")
    return main()


if __name__ == "__main__":
    sys.exit(entry())
