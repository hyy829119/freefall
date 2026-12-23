"""Offline tests for the 6 high-ROI planning/execution enhancements inspired by MiniSkydive."""

from __future__ import annotations

import asyncio
import io
import json

import brain_host
import httpx
from PIL import Image

from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.brain.loop import Brain, BrainConfig
from freefall.brain.memory import (
    InMemoryRecallStore,
    RollingMemory,
    parse_recall_directive,
    sample_motion_frames,
)
from freefall.brain.reflector import PostActionReflector, parse_reflection_json
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.commands import Command, parse_line
from freefall.config import CWD_CONFIG_UNTRUSTED, load_config
from freefall.decide.fake import FakeDecider
from freefall.providers.base import Message, StreamTiming
from freefall.providers.fake import FakeProvider
from freefall.providers.openai_compatible import OpenAICompatibleProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.elements import ElementStore
from freefall.tasks import TaskStore
from freefall.types import Frame


def _make_jpeg(w: int = 320, h: int = 180, color: tuple[int, int, int] = (230, 235, 240)) -> bytes:
    img = Image.new("RGB", (w, h), color)
    buf = io.BytesIO()
    img.save(buf, format="JPEG", quality=85)
    return buf.getvalue()


def _frame(seq: int, *, w: int = 320, h: int = 180, t: float | None = None, color=(230, 235, 240), changed=True):
    return Frame(_make_jpeg(w, h, color), w, h, t if t is not None else float(seq), seq=seq, changed=changed)


class _ScriptedEffortProvider:
    """Offline provider recording messages, images, and per-call reasoning_effort."""

    name = "openai-compatible:test-vlm"
    supports_images = True
    supports_audio_in = False

    def __init__(self, responses: list[str | tuple[str, StreamTiming]]):
        self._responses = list(responses)
        self.calls: list[dict] = []
        self.timing = StreamTiming()

    async def stream(self, messages, *, images=(), tools=(), max_tokens=800, reasoning_effort=None):
        self.calls.append(
            {
                "messages": list(messages),
                "images": list(images),
                "max_tokens": max_tokens,
                "reasoning_effort": reasoning_effort,
            }
        )
        item = self._responses.pop(0)
        if isinstance(item, tuple):
            text, timing = item
            self.timing = timing
        else:
            text = item
            self.timing = StreamTiming(finished=True)
        if text:
            yield text


def _make_brain(monkeypatch, tmp_path, provider, *, elements=None, **cfg_kw) -> tuple[Brain, FrameRing]:
    brain_host.as_brain_host(monkeypatch, "windows")
    ring = FrameRing()
    clock = SessionClock()
    dec = FakeDecider({"risk": 0.0, "step_done": 0.9})
    gate = SafetyGate(dec, live=True, confirmations=False, platform="windows")
    defaults = dict(
        dry_run=False,
        max_turns=8,
        app_response_timeout_s=0.05,
        early_done_threshold=None,
        verify_done=True,
        platform="windows",
        state_diff=False,
    )
    defaults.update(cfg_kw)
    brain = Brain(
        provider=provider,
        decider=dec,
        ring=ring,
        executor=Executor(DryRunBackend(), clock),
        gate=gate,
        clock=clock,
        telemetry=None,
        tasks=TaskStore(tmp_path / f"tasks_{id(provider)}.sqlite"),
        killswitch=KillSwitch(),
        printer=lambda _: None,
        elements=elements,
        config=BrainConfig(**defaults),
    )
    return brain, ring


def test_system2_verifies_done_rejects_premature_completion_and_guides_milestone_plan(monkeypatch, tmp_path):
    provider = _ScriptedEffortProvider(
        [
            # Turn 1 (System 1): click then prematurely claim done
            'click 100 50 left\ndone "clicked"\n',
            # System 2 reflect on done: rejects premature done and gives ordered milestone plan
            json.dumps(
                {
                    "task_completed": False,
                    "should_continue": True,
                    "next_action_plan": "Milestone 1: press ctrl+s to save; Milestone 2: write done.",
                }
            ),
            # Turn 2 (System 1): follows milestone plan and finishes
            'press ctrl+s\ndone "saved document"\n',
            # System 2 reflect on done: confirms completion visually
            json.dumps({"task_completed": True, "should_continue": False, "next_action_plan": ""}),
        ]
    )
    brain, ring = _make_brain(
        monkeypatch,
        tmp_path,
        provider,
        post_reflect="smart",
        reflect_effort="low",
        rolling_memory=True,
        compare_prev_frame=False,
    )
    ring.push(_frame(1, color=(200, 200, 200)))

    orig_exec = brain.executor.execute
    seq = {"n": 1}

    async def exec_and_push(cmd, frame):
        res = await orig_exec(cmd, frame)
        seq["n"] += 1
        ring.push(_frame(seq["n"], color=(200 - seq["n"] * 20, 220, 240)))
        return res

    brain.executor.execute = exec_and_push
    result = asyncio.run(brain.run("Open file and save it"))
    assert result.status == "done" and result.summary == "saved document"
    assert len(provider.calls) == 4
    # System 2 calls ran with low reasoning effort on the exact same system prompt prefix.
    assert provider.calls[1]["reasoning_effort"] == "low"
    assert provider.calls[3]["reasoning_effort"] == "low"
    assert provider.calls[0]["messages"][0].content == provider.calls[1]["messages"][0].content
    assert provider.calls[1]["messages"][0].content == provider.calls[2]["messages"][0].content
    assert "[MODE: LOW_THINK_REFLECT]" in provider.calls[1]["messages"][-1].content
    # Turn 2 System 1 saw the milestone plan from System 2.
    assert "Milestone 1: press ctrl+s to save" in provider.calls[2]["messages"][-1].content
    # Recall store is cleaned up at task end (privacy).
    assert len(brain._recall_store) == 0


def test_escalate_verb_hands_off_to_system2_with_in_memory_recall_and_post_think_sync(monkeypatch, tmp_path):
    cmd = parse_line('escalate "WPS dialog unclear"')
    assert isinstance(cmd, Command) and cmd.verb == "escalate" and cmd.args["text"] == "WPS dialog unclear"
    assert parse_line("Escalate the issue to support") is None  # capitalized prose stays ignored

    provider = _ScriptedEffortProvider(
        [
            # Turn 1: initial click
            "click 80 40 left\n",
            # Turn 2: System 1 escalates immediately (and any trailing line after escalate is ignored)
            'escalate "dialog unclear"\nclick 10 10 left\n',
            # System 2 round 1: requests in-memory recall of Turn 1
            json.dumps(
                {
                    "task_completed": False,
                    "should_continue": True,
                    "next_action_plan": "recall_history turns 1-2",
                }
            ),
            # System 2 round 2 (after seeing recalled frames/actions): prescribes final step
            json.dumps(
                {
                    "task_completed": False,
                    "should_continue": True,
                    "next_action_plan": "Press enter to confirm the WPS dialog, then done.",
                }
            ),
            # Turn 3: executes prescribed action and completes
            'press enter\ndone "confirmed"\n',
            # System 2 confirms completion
            json.dumps({"task_completed": True, "should_continue": False, "next_action_plan": 'say "All done!"'}),
        ]
    )
    brain, ring = _make_brain(
        monkeypatch,
        tmp_path,
        provider,
        post_reflect="smart",
        rolling_memory=True,
        compare_prev_frame=False,
    )
    ring.push(_frame(1, color=(210, 210, 210)))

    orig_exec = brain.executor.execute
    executed_verbs: list[str] = []
    seq = {"n": 1}

    async def exec_and_push(cmd, frame):
        executed_verbs.append(cmd.verb)
        res = await orig_exec(cmd, frame)
        seq["n"] += 1
        ring.push(_frame(seq["n"], color=(180, 190 + seq["n"] * 5, 220)))
        return res

    brain.executor.execute = exec_and_push

    # Simulate a live frame arriving while System 2 is thinking on call index 3 (recall round 2).
    orig_stream = provider.stream

    async def stream_with_post_think_frame(messages, *, images=(), **kwargs):
        call_idx = len(provider.calls)
        async for chunk in orig_stream(messages, images=images, **kwargs):
            yield chunk
        if call_idx == 3:
            seq["n"] += 1
            ring.push(_frame(seq["n"], color=(120, 150, 200)))

    provider.stream = stream_with_post_think_frame
    result = asyncio.run(brain.run("Confirm WPS dialog"))
    assert result.status == "done"
    # `escalate` never reached executor, and the line after `escalate` (`click 10 10`) was ignored!
    assert executed_verbs == ["click", "press", "done"]
    # Recall round attached recalled screenshot + history text.
    assert "[RECALLED IN-MEMORY HISTORY]" in provider.calls[3]["messages"][-1].content
    assert len(provider.calls[3]["images"]) >= 1
    # Turn 3 received the live frame that arrived during System 2 thinking with re-grounding notice.
    assert "Live screen updated while planning" in provider.calls[4]["messages"][-1].content
    # System 2 final `say "All done!"` was delivered cleanly.
    assert "All done!" in brain.said
    assert len(brain._recall_store) == 0


def test_rolling_memory_append_only_hysteresis_compaction_ephemeral_and_interrupt():
    mem = RollingMemory("SYSTEM", max_tokens=4096, reserve_output_tokens=2048)  # input_budget = 2048
    assert mem.prefix_epoch == 0

    # Under 90% budget: pure append-only, zero mutations, prefix_epoch stays 0.
    for i in range(4):
        evicted = mem.append_pair(f"Turn {i} user " + ("a" * 80), f"click {i} 10 left", tag=f"t{i}")
        assert not evicted
    assert mem.prefix_epoch == 0

    # Ephemeral probe never mutates rolling memory or bumps prefix_epoch.
    before_stats = mem.stats()
    ephem = mem.messages_with_ephemeral_user("ephemeral screen watch probe")
    assert ephem[-1].role == "user" and "ephemeral" in ephem[-1].content
    assert mem.stats() == before_stats

    # Push past 90% (~1843 tokens): triggers hysteresis block compaction down to ~50%.
    evicted_any = False
    for i in range(4, 30):
        if mem.append_pair(f"Turn {i} user " + ("x" * 360), f"click {i} 20 left " + ("y" * 120), tag=f"t{i}"):
            evicted_any = True
            break
    assert evicted_any
    st = mem.stats()
    assert st["eviction_events"] == 1 and st["prefix_epoch"] == 1 and st["has_compaction_summary"] is True
    # Strict system -> user -> assistant -> ... alternation holds after compaction.
    roles = [m.role for m in mem.messages()]
    assert roles[0] == "system"
    assert all(roles[idx] == ("user" if idx % 2 == 1 else "assistant") for idx in range(1, len(roles)))

    # Server max_model_len auto-clamping.
    mem2 = RollingMemory("SYS", max_tokens=32768)
    assert mem2.set_server_max_model_len(16384) == 16384
    assert mem2.set_server_max_model_len(65536) == 32768  # never raises above configured max_tokens

    # Lossless interrupt commit records ONLY executed lines, never unexecuted lines.
    mem3 = RollingMemory("SYS")
    mem3.commit_interrupted(["click 100 100 left"], user_summary="Turn 1 user")
    msgs3 = mem3.messages()
    assert [m.role for m in msgs3] == ["system", "user", "assistant"]
    assert msgs3[2].content == "click 100 100 left\n# interrupted by user"


def test_stable_system_prompt_stays_immutable_when_element_table_fluctuates(monkeypatch, tmp_path):
    store = ElementStore()
    store.receive(
        {
            "table": "t1",
            "frame_seq": 1,
            "frame": [320, 180],
            "elements": [{"n": 1, "role": "button", "title": "OK", "x": 50, "y": 50, "w": 40, "h": 20}],
        }
    )
    provider = _ScriptedEffortProvider(["click 50 50 left\n", 'done "ok"\n'])
    brain, ring = _make_brain(
        monkeypatch,
        tmp_path,
        provider,
        elements=store,
        post_reflect="off",
        rolling_memory=True,
        compare_prev_frame=False,
    )
    ring.push(_frame(1, w=320, h=180))

    orig_exec = brain.executor.execute

    async def exec_and_push_different_size(cmd, frame):
        res = await orig_exec(cmd, frame)
        # Frame 2 has no matching element table (different dimensions -> store returns None).
        ring.push(_frame(2, w=400, h=200))
        return res

    brain.executor.execute = exec_and_push_different_size
    res = asyncio.run(brain.run("Click OK"))
    assert res.status == "done" and len(provider.calls) == 2
    assert provider.calls[0]["messages"][0].content == provider.calls[1]["messages"][0].content
    assert "press #N" in provider.calls[0]["messages"][0].content


def test_stale_post_action_frame_warning_and_period_3_cycle_replan(monkeypatch, tmp_path):
    # 1. Stale post-action frame warning when no newer frame arrives after click.
    p_stale = _ScriptedEffortProvider(["click 100 50 left\n", 'done "checked"\n'])
    brain_s, ring_s = _make_brain(
        monkeypatch, tmp_path, p_stale, post_reflect="off", verify_done=False, compare_prev_frame=False
    )
    ring_s.push(_frame(1))
    res_s = asyncio.run(brain_s.run("Click play button"))
    assert res_s.status == "done" and len(p_stale.calls) == 2
    assert "could NOT be confirmed as fresh" in p_stale.calls[1]["messages"][-1].content
    assert "Do NOT blindly repeat" in p_stale.calls[1]["messages"][-1].content

    # 2. Period-3 cycle detection (`A -> B -> C -> A -> B -> C`) triggers System 2 replan!
    p_cyc = _ScriptedEffortProvider(
        [
            "click 10 10 left\n",
            "click 20 20 left\n",
            "click 30 30 left\n",
            "click 10 10 left\n",
            "click 20 20 left\n",
            "click 30 30 left\n",
            # System 2 fires right after the 6th turn completes the 3-step cycle!
            json.dumps(
                {
                    "task_completed": False,
                    "should_continue": True,
                    "next_action_plan": "Abandon clicking and press ctrl+f then done.",
                }
            ),
            'press ctrl+f\ndone "opened find bar"\n',
            json.dumps({"task_completed": True, "should_continue": False, "next_action_plan": ""}),
        ]
    )
    brain_c, ring_c = _make_brain(
        monkeypatch,
        tmp_path,
        p_cyc,
        max_turns=10,
        post_reflect="smart",
        fast_burst_max_turns=20,  # ensure cycle_or_stuck (not burst_cap) triggered reflection
        rolling_memory=True,
        compare_prev_frame=False,
    )
    ring_c.push(_frame(1))
    orig_exec = brain_c.executor.execute
    seq = {"n": 1}

    async def exec_and_push(cmd, frame):
        res = await orig_exec(cmd, frame)
        seq["n"] += 1
        ring_c.push(_frame(seq["n"], color=(200, 150 + (seq["n"] * 13) % 90, 180)))
        return res

    brain_c.executor.execute = exec_and_push
    res_c = asyncio.run(brain_c.run("Open find bar"))
    assert res_c.status == "done" and res_c.summary == "opened find bar"
    # Call index 6 is System 2 triggered specifically by the 3-step cycle.
    assert "trigger: cycle_or_stuck" in p_cyc.calls[6]["messages"][-1].content
    assert "Abandon clicking and press ctrl+f" in p_cyc.calls[7]["messages"][-1].content


def test_reasoning_exhausted_no_thinking_rescue_in_system1_and_system2(monkeypatch, tmp_path):
    # 1. System 1 rescue: empty content + reasoning_tail triggers no-thinking rescue -> succeeds!
    t_empty = StreamTiming(reasoning_tokens=180, truncated=True)
    t_empty.record_reasoning("I see the Done button at (160, 90); next I should emit done.")
    p_s1 = _ScriptedEffortProvider(
        [
            ("", t_empty),
            'done "rescued cleanly"\n',
        ]
    )
    brain, ring = _make_brain(monkeypatch, tmp_path, p_s1, post_reflect="off", verify_done=False, reasoning_rescue=True)
    ring.push(_frame(1))
    res = asyncio.run(brain.run("Finish task"))
    assert res.status == "done" and res.summary == "rescued cleanly"
    assert len(p_s1.calls) == 2
    assert p_s1.calls[1]["reasoning_effort"] == "none"
    assert p_s1.calls[1]["messages"][-2].role == "assistant"
    assert "[Completed reasoning excerpt]" in p_s1.calls[1]["messages"][-2].content
    assert p_s1.calls[1]["messages"][-1].role == "user"

    # 2. System 2 reflector rescue: empty content + reasoning_tail -> rescues JSON cleanly!
    t_ref_empty = StreamTiming(reasoning_tokens=220, truncated=True)
    t_ref_empty.record_reasoning("The screenshot shows Notepad saved. So task_completed=true.")
    p_s2 = _ScriptedEffortProvider(
        [
            ("", t_ref_empty),
            json.dumps({"task_completed": True, "should_continue": False, "next_action_plan": ""}),
        ]
    )
    reflector = PostActionReflector(p_s2, effort="low", rescue_on_empty=True)
    mem = RollingMemory("SYS")
    rep = asyncio.run(
        reflector.evaluate(goal="Save Notepad", turn=1, executed_actions=["press ctrl+s"], memory=mem, frame=_frame(1))
    )
    assert rep.rescued is True and rep.decision.task_completed is True and rep.decision.should_continue is False
    assert p_s2.calls[1]["reasoning_effort"] == "none"
    assert [m.role for m in p_s2.calls[1]["messages"][-3:]] == ["user", "assistant", "user"]


def test_single_frame_post_action_crosshair_and_motion_frame_tiering(monkeypatch, tmp_path):
    # 1. Single-frame post-action red crosshair sends 1 image (not 2) with red crosshair on current frame.
    f1 = _frame(1, w=320, h=180, color=(235, 235, 235))
    f2 = _frame(2, w=320, h=180, color=(220, 230, 240))
    provider = _ScriptedEffortProvider(["click 160 90 left\n", 'done "ok"\n'])
    brain, ring = _make_brain(
        monkeypatch,
        tmp_path,
        provider,
        post_reflect="off",
        verify_done=False,
        compare_prev_frame=True,
        single_frame_crosshair=True,
    )
    ring.push(f1)
    orig_exec = brain.executor.execute

    async def exec_and_push(cmd, frame):
        res = await orig_exec(cmd, frame)
        ring.push(f2)
        return res

    brain.executor.execute = exec_and_push
    res = asyncio.run(brain.run("Click center"))
    assert res.status == "done" and len(provider.calls) == 2
    assert len(provider.calls[1]["images"]) == 1
    sent_frame = provider.calls[1]["images"][0]
    assert sent_frame.jpeg != f2.jpeg  # red crosshair drawn on in-memory copy
    with Image.open(io.BytesIO(sent_frame.jpeg)) as im:
        r, g, b = im.getpixel((160, 90))
        assert r > 180 and g < 90 and b < 90
    assert "Post-action calibration" in provider.calls[1]["messages"][-1].content
    assert "160, 90 px" in provider.calls[1]["messages"][-1].content

    # 2. Multi-frame resolution tiering: intermediate frames compacted to <= 640px, final frame stays full-res.
    big_frames = [_frame(i, w=1600, h=900, color=(100 + i * 20, 120, 140)) for i in range(1, 6)]
    sampled = sample_motion_frames(big_frames, max_frames=3, intermediate_max_edge=640)
    assert len(sampled) == 3
    assert max(sampled[0].width, sampled[0].height) <= 640
    assert max(sampled[1].width, sampled[1].height) <= 640
    assert (sampled[2].width, sampled[2].height) == (1600, 900)


def test_vllm_chat_template_kwargs_detect_max_model_len_and_recall_parser(monkeypatch):
    # 1. Recall directive parser & JSON parser alias handling.
    assert parse_recall_directive("recall_history turns 2-5") == {
        "kind": "turns",
        "count": None,
        "start": 2,
        "end": 5,
        "keyword": "",
    }
    assert parse_recall_directive('recall_history seq 1..6 "save"')["keyword"] == "save"
    assert parse_recall_directive("recall_history last 3")["count"] == 3
    assert parse_recall_directive("run_bash rm -rf /") is None  # never executes arbitrary shell!

    d = parse_reflection_json('```json\n{"task_completed": false, "need_continue": true, "next_step": "click OK"}\n```')
    assert d.task_completed is False and d.should_continue is True and d.next_action_plan == "click OK"

    # 2. InMemoryRecallStore recalls bounded frames cleanly without writing to disk.
    store = InMemoryRecallStore(max_records=10)
    for i in range(1, 5):
        store.record(turn=i, frame=_frame(i, w=1280, h=720), actions=[f"click {i * 10} 20 left"])
    rec = store.recall(parse_recall_directive("recall_history turns 1-4"), max_frames=2)
    assert rec.total_matched_turns == 4 and len(rec.frames) == 2
    assert max(rec.frames[0].width, rec.frames[0].height) <= 640
    assert (rec.frames[1].width, rec.frames[1].height) == (1280, 720)

    # 3. OpenAICompatibleProvider: vLLM chat_template_kwargs + selective drop + cached_tokens + reasoning_tail + /models.
    p = OpenAICompatibleProvider("qwen3-vl", None, "http://127.0.0.1:8000/v1", vendor="vllm")
    fast_body = p.payload([Message("user", "hi")], [], 200, reasoning_effort="none")
    slow_body = p.payload([Message("user", "hi")], [], 200, reasoning_effort="low")
    assert fast_body["chat_template_kwargs"] == {"enable_thinking": False}
    assert slow_body["chat_template_kwargs"] == {"enable_thinking": True}

    seen_bodies: list[dict] = []

    def mock_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/models"):
            return httpx.Response(200, json={"data": [{"id": "qwen3-vl", "max_model_len": 65536}]})
        body = json.loads(request.content.decode("utf-8"))
        seen_bodies.append(body)
        if "chat_template_kwargs" in body:
            return httpx.Response(400, json={"error": {"message": "Unknown parameter: chat_template_kwargs"}})
        sse = (
            'data: {"choices":[{"delta":{"reasoning_content":"step by step"}}]}\n\n'
            'data: {"choices":[{"delta":{"content":"done \\"ok\\""},"finish_reason":"stop"}],'
            '"usage":{"prompt_tokens":500,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":420}}}\n\n'
            "data: [DONE]\n\n"
        )
        return httpx.Response(200, text=sse, headers={"content-type": "text/event-stream"})

    transport = httpx.MockTransport(mock_handler)
    assert asyncio.run(p.detect_max_model_len(transport=transport)) == 65536

    orig_client = httpx.AsyncClient
    monkeypatch.setattr(httpx, "AsyncClient", lambda **kw: orig_client(**{**kw, "transport": transport}))

    async def collect():
        out = []
        async for ch in p.stream([Message("user", "hi")], max_tokens=200, reasoning_effort="none"):
            out.append(ch)
        return "".join(out)

    text = asyncio.run(collect())
    assert text == 'done "ok"'
    assert len(seen_bodies) == 2
    assert "chat_template_kwargs" in seen_bodies[0] and "chat_template_kwargs" not in seen_bodies[1]
    assert seen_bodies[1]["reasoning_effort"] == "none"
    assert p.timing.reasoning_tail == "step by step"
    assert p.timing.cached_tokens == 420


def test_new_planning_config_keys_are_untrusted_in_cwd_and_env_overridable(monkeypatch):
    new_keys = (
        "post_reflect",
        "reflect_effort",
        "reflect_max_tokens",
        "fast_burst_max_turns",
        "rolling_memory",
        "memory_max_tokens",
        "single_frame_crosshair",
        "reasoning_rescue",
    )
    for key in new_keys:
        assert key in CWD_CONFIG_UNTRUSTED, key

    monkeypatch.setenv("FREEFALL_POST_REFLECT", "always")
    monkeypatch.setenv("FREEFALL_REFLECT_EFFORT", "medium")
    monkeypatch.setenv("FREEFALL_FAST_BURST_MAX_TURNS", "5")
    monkeypatch.setenv("FREEFALL_ROLLING_MEMORY", "0")
    monkeypatch.setenv("FREEFALL_SINGLE_FRAME_CROSSHAIR", "0")
    monkeypatch.setenv("FREEFALL_REASONING_RESCUE", "0")
    cfg = load_config()
    assert cfg.post_reflect == "always"
    assert cfg.reflect_effort == "medium"
    assert cfg.fast_burst_max_turns == 5
    assert cfg.rolling_memory is False
    assert cfg.single_frame_crosshair is False
    assert cfg.reasoning_rescue is False
    # FakeProvider default in "auto" mode stays skipped unless explicitly opted in.
    assert FakeProvider().name.startswith("fake:")


def test_review_round1_to_round5_edge_cases_and_invariants(monkeypatch, tmp_path):
    # R1-1: System 2 rejecting done on the LAST turn returns `unverified`, never false `done`.
    p_last = _ScriptedEffortProvider(
        [
            'click 100 50 left\ndone "premature"\n',
            json.dumps({"task_completed": False, "should_continue": True, "next_action_plan": "still need save"}),
        ]
    )
    b_last, r_last = _make_brain(
        monkeypatch, tmp_path, p_last, max_turns=1, post_reflect="smart", verify_done=False, compare_prev_frame=False
    )
    r_last.push(_frame(1))
    orig_exec_l = b_last.executor.execute

    async def exec_push_l(cmd, frame):
        res = await orig_exec_l(cmd, frame)
        r_last.push(_frame(2, color=(120, 130, 140)))
        return res

    b_last.executor.execute = exec_push_l
    res_l = asyncio.run(b_last.run("Open and save"))
    assert res_l.status == "unverified" and "System 2 rejected" in (res_l.error or "")

    # R1-3: Esc x2 (killswitch) during System 2 streaming aborts reflection immediately.
    class _SlowReflectProvider(_ScriptedEffortProvider):
        async def stream(self, messages, *, images=(), tools=(), max_tokens=800, reasoning_effort=None):
            call_idx = len(self.calls)
            self.calls.append({"messages": list(messages), "reasoning_effort": reasoning_effort})
            if call_idx == 0:
                yield 'escalate "need plan"\n'
                return
            yield '{"task_completed": '
            b_kill.killswitch.trigger("Esc x2")
            yield 'true, "should_continue": false, "next_action_plan": ""}'

    p_kill = _SlowReflectProvider([])
    b_kill, r_kill = _make_brain(
        monkeypatch, tmp_path, p_kill, post_reflect="smart", rolling_memory=True, compare_prev_frame=False
    )
    r_kill.push(_frame(1))
    res_kill = asyncio.run(b_kill.run("Cancel during reflect"))
    assert res_kill.status == "stopped" and "Esc x2" in res_kill.summary

    # R2-1 & R2-4: Denied `type` secrets NEVER leak into RollingMemory or InMemoryRecallStore; RAM cap holds.
    p_sec = _ScriptedEffortProvider(['type "SuperSecretPwd999"\n', 'done "done"\n'])
    b_sec, r_sec = _make_brain(
        monkeypatch,
        tmp_path,
        p_sec,
        post_reflect="off",
        rolling_memory=True,
        verify_done=False,
        compare_prev_frame=False,
    )
    # Deny typing to simulate user declining confirmation on a password field.
    b_sec.gate = SafetyGate(
        FakeDecider({"risk": 1.0, "step_done": 0.9}), live=True, confirmations=True, confirm=None, platform="windows"
    )
    r_sec.push(_frame(1))
    asyncio.run(b_sec.run("Enter password"))
    mem_dump = " ".join(m.content for m in b_sec._memory.messages())
    assert "SuperSecretPwd999" not in mem_dump
    store_cap = InMemoryRecallStore(max_records=10, max_bytes=300 * 1024)
    big_blob = Frame(b"x" * (200 * 1024), 320, 180, 1.0, seq=1)
    for i in range(1, 5):
        store_cap.record(turn=i, frame=Frame(big_blob.jpeg, 320, 180, float(i), seq=i), actions=["click 1 1 left"])
    assert len(store_cap) == 1  # 4MB/300KB RAM cap evicted older frames cleanly

    # R2-3: RollingMemory preserves existing compaction summary when no further middle pairs can be evicted.
    mem_edge = RollingMemory("SYS", max_tokens=4096, reserve_output_tokens=2048)
    for i in range(25):
        mem_edge.append_pair(f"U{i} " + ("a" * 350), f"A{i} " + ("b" * 100))
    assert mem_edge.stats()["has_compaction_summary"] is True
    # Shrink budget with a huge trailing user message when only summary + 1 pair remain -> summary preserved!
    mem_edge.append_user("Huge trailing turn " + ("z" * 8000))
    assert mem_edge.stats()["has_compaction_summary"] is True

    # R3-1 & R3-2 & R3-3: Strict role alternation on rescue, loopback-only /models auto-detect, vLLM effort drop.
    t_empty = StreamTiming(reasoning_tokens=100, truncated=True)
    t_empty.record_reasoning("Thinking about next click.")
    p_alt = _ScriptedEffortProvider([("", t_empty), 'done "ok"\n'])
    b_alt, r_alt = _make_brain(
        monkeypatch, tmp_path, p_alt, post_reflect="off", verify_done=False, reasoning_rescue=True
    )
    r_alt.push(_frame(1))
    assert asyncio.run(b_alt.run("Check alternation")).status == "done"
    rescue_roles = [m.role for m in p_alt.calls[1]["messages"]]
    assert rescue_roles == ["system", "user", "assistant", "user"]

    cloud_p = OpenAICompatibleProvider(
        "qwen3.8-max", "k", "https://dashscope.aliyuncs.com/compatible-mode/v1", vendor="openai-compatible"
    )
    local_p = OpenAICompatibleProvider("qwen3-vl", None, "http://127.0.0.1:8000/v1", vendor="vllm")
    assert cloud_p.should_auto_detect_max_model_len() is False
    assert local_p.should_auto_detect_max_model_len() is True

    # R4-1: Period-3 cycle (`A -> B -> C -> A -> B -> C`) blocks Turn 7=`A` cleanly when post_reflect="off"!
    p_c3 = _ScriptedEffortProvider(
        [
            "click 10 10 left\n",
            "click 20 20 left\n",
            "click 30 30 left\n",
            "click 10 10 left\n",
            "click 20 20 left\n",
            "click 30 30 left\n",
            "click 10 10 left\n",  # Turn 7: 3rd repetition of A -> MUST be blocked immediately!
        ]
    )
    b_c3, r_c3 = _make_brain(monkeypatch, tmp_path, p_c3, max_turns=9, post_reflect="off", compare_prev_frame=False)
    r_c3.push(_frame(1))
    orig_exec_3 = b_c3.executor.execute
    seq3 = {"n": 1}

    async def exec_push_3(cmd, frame):
        res = await orig_exec_3(cmd, frame)
        seq3["n"] += 1
        r_c3.push(_frame(seq3["n"], color=(150, 100 + seq3["n"] * 10, 200)))
        return res

    b_c3.executor.execute = exec_push_3
    res_c3 = asyncio.run(b_c3.run("Break 3-step loop"))
    assert res_c3.status == "stuck" and "3-step loop" in (res_c3.error or "") and len(p_c3.calls) == 7

    # R5-1: Inline <think>...</think> + trailing prose with extra braces parsed cleanly by raw_decode.
    d_think = parse_reflection_json(
        "<think>Checking {state} on screen.</think>\n"
        '{"task_completed": true, "should_continue": false, "next_action_plan": "say \\"Done\\""}\n'
        "Note: {extra trailing text}"
    )
    assert (
        d_think.task_completed is True and d_think.should_continue is False and 'say "Done"' in d_think.next_action_plan
    )
