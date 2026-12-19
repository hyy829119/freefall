"""public #2286: a separate brain reports sanitized self-hosted endpoints for disclosure."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

from jsonschema import Draft202012Validator

from freefall import config as config_mod
from freefall.config import Config, load_config
from freefall.safety.egress import UNKNOWN_ENDPOINT, sanitize_endpoint, self_hosted_endpoints
from freefall.server.session import Session

SPEC = json.loads(
    (Path(__file__).resolve().parents[1] / "protocol" / "freefall-protocol.v1.json").read_text(encoding="utf-8")
)
VALIDATOR = Draft202012Validator(SPEC)


class _FakeWS:
    def __init__(self) -> None:
        self.sent: list[dict] = []

    async def send(self, msg: str) -> None:
        self.sent.append(json.loads(msg))


def _create(cfg: Config, *, capabilities: list[str] | None = None) -> dict:
    async def run() -> dict:
        ws = _FakeWS()
        payload: dict = {"mode": "dry-run", "modes": ["dry-run"]}
        if capabilities is not None:
            payload["capabilities"] = capabilities
        await Session(cfg, ws=ws).create(payload)
        return next(ev for ev in ws.sent if ev["type"] == "session.created")

    ev = asyncio.run(run())
    assert not list(VALIDATOR.iter_errors(ev)), ev
    return ev


def test_older_clients_without_capability_receive_no_endpoints_field(monkeypatch):
    monkeypatch.setenv("FREEFALL_OLLAMA_BASE_URL", "https://gpu-box.example/v1")
    cfg = Config(provider="ollama:example", decider="local", stt="off")
    ev = _create(cfg, capabilities=["ax.query"])
    assert "endpoints" not in ev["data"]


def test_env_and_explicit_config_remote_endpoints_are_reported_when_negotiated(monkeypatch, tmp_path):
    # 1. Brain process environment override (unknown to a separate client).
    monkeypatch.setenv("FREEFALL_OLLAMA_BASE_URL", "https://gpu-box.example/v1")
    cfg_env = Config(provider="ollama:example", decider="local", stt="off")
    ev_env = _create(cfg_env, capabilities=["ax.query", "disclosure.endpoints"])
    assert ev_env["data"]["endpoints"] == {"provider": "https://gpu-box.example"}

    # 2. Explicit --config file (unknown to a separate client).
    monkeypatch.delenv("FREEFALL_OLLAMA_BASE_URL", raising=False)
    conf = tmp_path / "custom.toml"
    conf.write_text(
        'provider = "ollama:example"\n'
        'decider = "structured:vllm:qwen"\n'
        'stt = "openai-compatible:whisper"\n'
        "[base_urls]\n"
        'ollama = "https://gpu-box.example:8443/v1"\n'
        'vllm = "https://safety-box.example/v1"\n'
        'openai-compatible = "https://stt-box.example:9443/v1"\n',
        encoding="utf-8",
    )
    monkeypatch.setattr(config_mod, "CONFIG_PATHS", [tmp_path / "none.toml"])
    cfg_file = load_config(path=conf)
    ev_file = _create(cfg_file, capabilities=["disclosure.endpoints"])
    assert ev_file["data"]["endpoints"] == {
        "provider": "https://gpu-box.example:8443",
        "decider": "https://safety-box.example",
        "stt": "https://stt-box.example:9443",
    }


def test_credentials_path_query_and_fragment_are_never_sent(monkeypatch):
    monkeypatch.setenv(
        "FREEFALL_OLLAMA_BASE_URL",
        "https://alice:top-secret-pw@example.com:8443/v1/chat?token=abc#frag",
    )
    cfg = Config(provider="ollama:example", decider="local", stt="off")
    ev = _create(cfg, capabilities=["disclosure.endpoints"])
    ep = ev["data"]["endpoints"]["provider"]
    assert ep == "https://example.com:8443"
    for leaked in ("alice", "top-secret-pw", "/v1", "chat", "token", "abc", "frag"):
        assert leaked not in ep


def test_malformed_or_missing_endpoints_report_unknown_and_loopback_is_preserved(monkeypatch):
    assert sanitize_endpoint("http://[::1]:8000/v1") == "http://[::1]:8000"
    assert sanitize_endpoint("http://localhost:11434/v1") == "http://localhost:11434"
    for bad in ("", "   ", "not-a-url", "ftp://gpu-box.example", "https://gpu-box.example:99999", "https:///v1"):
        assert sanitize_endpoint(bad) == UNKNOWN_ENDPOINT, bad

    monkeypatch.setenv("FREEFALL_OLLAMA_BASE_URL", "not-a-valid-url")
    cfg = Config(provider="ollama:example", decider="nemotron", stt="off")
    ev = _create(cfg, capabilities=["disclosure.endpoints"])
    assert ev["data"]["endpoints"] == {
        "provider": UNKNOWN_ENDPOINT,
        "decider": "http://127.0.0.1:8000",
    }


def test_non_self_hosted_and_local_voice_jobs_produce_empty_endpoints():
    cfg = Config(provider="fake:demo", decider="local", stt="whisper-local")
    ev = _create(cfg, capabilities=["disclosure.endpoints"])
    assert ev["data"]["endpoints"] == {}
    assert (
        self_hosted_endpoints(
            Config(provider="fake:demo", decider="local", stt="openai-compatible:whisper"),
            voice_local=True,
        )
        == {}
    )
