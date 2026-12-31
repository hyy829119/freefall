"""Simulated tasks, with no network or desktop access."""

import asyncio
from dataclasses import replace
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from freefall.brain import Brain, done_state
from freefall.brain.escalation import MAX_REQUESTS, Escalation
from freefall.cli import _config_from_args, build_parser
from freefall.config import Config, ConfigError, load_config
from freefall.providers.base import prompt_cache_key
from freefall.providers.fake import FakeProvider
from freefall.providers.openai_responses import OpenAIResponses
from test_brain import make


def test_opt_in_and_precedence(monkeypatch, tmp_path):
    assert (Config().escalate_model, Config().planner_tools) == ("", "off")
    monkeypatch.setenv("FREEFALL_ESCALATE_MODEL", "anthropic:slow")
    monkeypatch.setenv("FREEFALL_PLANNER_TOOLS", "auto")
    file = tmp_path / "empty.toml"
    file.write_text("")
    cfg = load_config(file)
    assert (cfg.escalate_model, cfg.planner_tools) == ("anthropic:slow", "auto")
    args = build_parser().parse_args(
        ["run", "--model", "openai:fast", "--escalate-model", "openai:slow", "--planner-tools", "off"]
    )
    cfg = _config_from_args(args)
    assert (cfg.provider, cfg.escalate_model, cfg.planner_tools) == ("openai:fast", "openai:slow", "off")
    monkeypatch.setenv("FREEFALL_PLANNER_TOOLS", "invalid")
    with pytest.raises(ConfigError):
        load_config(file)


@pytest.mark.parametrize("progress", ["app", "pixels"])
def test_keys_and_progress_return_to_primary(monkeypatch, progress):
    base, _, _, _ = make([], verify_done=False, max_turns=6)
    fast = OpenAIResponses("fast")
    slow = OpenAIResponses("slow")
    events = []
    tele = SimpleNamespace(session_id="test-session", event=lambda kind, **kw: events.append((kind, kw)))
    brain = Brain(
        provider=fast,
        escalation_provider=slow,
        decider=base.decider,
        ring=base.ring,
        executor=base.executor,
        gate=base.gate,
        clock=base.clock,
        config=base.cfg,
        telemetry=tele,
        printer=lambda _: None,
    )
    calls = []

    async def stream(self, messages, **kwargs):
        calls.append((self.name, self.prompt_cache_key))
        if self is slow:
            self.timing = SimpleNamespace(input_tokens=42, output_tokens=7, cost_usd=0.01, first_token_at=None)
            if progress == "app":
                brain.frontmost_app = lambda: "New window"
            else:
                before = brain.ring.changes
                brain.ring.push(replace(brain.ring.newest(), jpeg=b"new pixels", t=brain.clock.now(), changed=True))
                assert brain.ring.changes == before + 1
            yield f"click {200 + len(calls)} 200\n"
        elif len(calls) < 3:
            yield "click 10 10\n"
        else:
            yield 'done "ok"\n'

    monkeypatch.setattr(OpenAIResponses, "stream", stream)
    result = asyncio.run(brain.run("test"))
    assert result.status == "done"
    assert [name for name, _ in calls] == [fast.name] * 2 + [slow.name] * 3 + [fast.name]
    assert calls[0][1] == calls[-1][1] == prompt_cache_key(tele.session_id)
    assert calls[2][1] != calls[0][1]
    assert [e["turn"] for k, e in events if k == "escalate_started"] == [3]
    usage = [e for k, e in events if k == "turn_done" and e["escalate_model"]]
    assert len(usage) == 3
    assert all((u["input_tokens"], u["output_tokens"], u["cost_usd"]) == (42, 7, 0.01) for u in usage)


@pytest.mark.parametrize("line", ['type "' + "x" * 2001 + '"\n', 'done "first"\n'])
def test_consecutive_refusals(monkeypatch, line):
    brain, fast, _, _ = make([line, line], verify_done=False)
    slow = brain.escalation_provider = FakeProvider(script=['done "ok"\n'])
    if line.startswith("done"):
        monkeypatch.setattr(done_state, "unconfirmed", Mock(side_effect=["wrong", "wrong", None]))
    result = asyncio.run(brain.run("test"))
    assert (result.status, len(fast.calls), len(slow.calls)) == ("done", 2, 1)
    assert brain.provider is fast


def test_stagnation_and_bounded_requests():
    brain, fast, _, _ = make(["wait 1\n"], max_turns=16, verify_done=False)
    slow = brain.escalation_provider = FakeProvider(script=["wait 1\n"])
    asyncio.run(brain.run("test"))
    assert len(slow.calls) == MAX_REQUESTS
    assert len(fast.calls) == 16 - MAX_REQUESTS


def test_progress_breaks_streak_and_cost_cap_survives_recovery():
    route = Escalation()

    def observe(**kw):
        route.observe(**{"changed": False, "acted": False, "refused": False, "repeated": False, "success": False, **kw})
        return route.request()

    assert not observe(refused=True)
    assert not observe(changed=True)
    assert not observe(refused=True)
    assert not observe(acted=True)
    assert observe(acted=True) == "no_effect"
    assert observe(success=True) == "no_effect"
    assert observe(changed=True) == "no_effect"
    assert not observe(repeated=True)
    assert not observe(refused=True)
    assert observe(refused=True) == "refused"
    assert observe(success=True) == "refused"
    assert not observe(repeated=True)
    assert route.remaining == 0


def test_unfinished_task_with_changing_pixels_gets_one_midpoint_review(monkeypatch):
    brain, fast, _, _ = make([], max_turns=9, verify_done=False)
    slow = brain.escalation_provider = FakeProvider(script=["wait 1\n"])
    calls = []
    events = []
    brain.telemetry = SimpleNamespace(event=lambda kind, **kw: events.append((kind, kw)))

    async def stream(self, messages, **kwargs):
        calls.append(self)
        # Each step changes the view without finishing the task.
        brain.ring.push(replace(brain.ring.newest(), jpeg=bytes([len(calls)]), t=brain.clock.now(), changed=True))
        yield f"click {100 + len(calls)} 200\n" if len(calls) < 9 else 'done "ok"\n'

    monkeypatch.setattr(FakeProvider, "stream", stream)
    result = asyncio.run(brain.run("test"))
    assert result.status == "done"
    assert calls == [fast] * 5 + [slow] * 3 + [fast]
    assert [(e["turn"], e["escalate_reason"]) for k, e in events if k == "escalate_started"] == [(6, "midpoint")]


def test_midpoint_does_not_repeat_an_earlier_escalation():
    route = Escalation()
    reasons = []
    for turn in range(1, 8):
        reasons.append(route.request())
        route.observe(changed=turn > 2, acted=True, refused=False, repeated=False, success=False)
    assert reasons == ["", "", "no_effect", "no_effect", "no_effect", "", ""]
    assert route.remaining == MAX_REQUESTS - 3


def test_completion_ends_sticky_sequence_before_next_task():
    brain, fast, _, _ = make(["click 100 100\n", "click 200 200\n", 'done "next"\n'], max_turns=6, verify_done=False)
    slow = brain.escalation_provider = FakeProvider(script=["click 300 300\n", 'done "first"\n'])

    async def run():
        assert (await brain.run("first task")).status == "done"
        assert brain.provider is fast
        assert (await brain.run("next task")).status == "done"

    asyncio.run(run())
    assert len(slow.calls) == 2
    assert len(fast.calls) == 3
