"""Offline tests: OpenAIDecisions and JevDecider fail closed on HTTP 4xx (#3460)."""

from __future__ import annotations

import asyncio
from contextlib import contextmanager
from unittest.mock import patch

import httpx
import pytest

from freefall.commands import parse_line
from freefall.decide.base import MalformedDecision, Question
from freefall.decide.jev import JevDecider
from freefall.decide.openai_decisions import OpenAIDecisions
from freefall.providers.base import ProviderError, blip_delay
from freefall.safety.gate import SafetyGate

from brain_host import as_brain_host

RISK = [Question("risk", "predicate", "how risky is this action")]
SECRET = "sk-" + "decider" * 5


def _make_hosted_decider(kind: str, base_url: str = "https://decisions-gateway.example/v1"):
    if kind == "decisions":
        return OpenAIDecisions(api_key="k", base_url=base_url)
    if kind == "openrouter-decisions":
        return JevDecider("typesafe/jev-1.14", api_key="k", base_url=base_url, openrouter=True)
    return JevDecider("jev-latest", api_key="k", base_url=base_url)


@contextmanager
def _mock_decider_reply(reply_fn):
    mock_client = httpx.AsyncClient(transport=httpx.MockTransport(reply_fn))
    with (
        patch("freefall.decide.openai_decisions.client", return_value=mock_client),
        patch("freefall.decide.jev.client", return_value=mock_client),
    ):
        try:
            yield
        finally:
            asyncio.run(mock_client.aclose())


@pytest.mark.parametrize("kind", ["decisions", "system-one", "openrouter-decisions"])
def test_http_4xx_rejection_makes_the_gate_ask_never_allow(monkeypatch, kind):
    as_brain_host(monkeypatch, "macos")
    decider = _make_hosted_decider(kind)
    gate = SafetyGate(decider=decider, platform="macos")
    cmd = parse_line("click 500 300")
    state = {"status": 400}

    def reply(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(state["status"], json={"error": {"message": f"rejected input {SECRET}"}})

    with _mock_decider_reply(reply), asyncio.Runner() as runner:
        for status in (400, 401, 403, 404, 413, 422):
            state["status"] = status
            v = runner.run(gate.check(cmd, None, "Task: open the weather app"))
            assert v.action == "confirm", (kind, status, v.action, v.backend)
            assert "malformed reply" in v.backend, (kind, status, v.backend)
            assert "decider failed" not in v.backend


@pytest.mark.parametrize("kind", ["decisions", "system-one", "openrouter-decisions"])
def test_http_4xx_rejection_raises_malformed_decision_without_leaking_url_or_body(kind):
    decider = _make_hosted_decider(kind)
    state = {"status": 400}

    def reply(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(state["status"], json={"error": {"message": f"rejected input {SECRET}"}})

    with _mock_decider_reply(reply), asyncio.Runner() as runner:
        for status in (400, 401, 403, 404, 413, 422):
            state["status"] = status
            with pytest.raises(MalformedDecision) as caught:
                runner.run(decider.decide(RISK))
            text = str(caught.value)
            assert f"HTTP {status}" in text
            assert SECRET not in text and "rejected input" not in text
            assert "decisions-gateway.example" not in text


@pytest.mark.parametrize("kind", ["decisions", "system-one", "openrouter-decisions"])
def test_busy_or_down_http_status_remains_a_failed_decider_without_leaking_url(kind):
    decider = _make_hosted_decider(kind)
    state: dict = {"status": 503, "headers": {}}

    def reply(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(
            state["status"], headers=state["headers"], json={"error": {"message": f"overloaded {SECRET}"}}
        )

    with _mock_decider_reply(reply), asyncio.Runner() as runner:
        for status, extra, expected_delay in ((408, {}, None), (429, {"Retry-After": "3"}, 3.0), (503, {}, 1.0)):
            state["status"] = status
            state["headers"] = extra
            with pytest.raises(ProviderError) as caught:
                runner.run(decider.decide(RISK))
            assert not isinstance(caught.value, MalformedDecision)
            assert caught.value.status == status
            assert blip_delay(caught.value) == expected_delay
            text = str(caught.value)
            assert SECRET not in text and "overloaded" not in text
            assert "decisions-gateway.example" not in text
