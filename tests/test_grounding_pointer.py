"""Offline tests for the decoupled GUI Grounding pointer lane (`FREEFALL_POINTER=grounding:...`).

Covers multi-format grounding output parsing (UI-TARS, Holo/Qwen-VL, JSON, XML,
Freefall lines, `<think>` stripping, norm1000/pixels/norm1 mapping), coarse-to-fine
local crop refinement, Brain + SafetyGate end-to-end execution, privacy guard box,
Esc-twice stop cancellation, CWD config trust boundary, Session mode rules, Live
ProviderGrounder compatibility, and `freefall doctor` pointer_check. 100% offline.
"""

from __future__ import annotations

import asyncio
from io import BytesIO

import pytest
from PIL import Image

from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.brain import Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.cli import pointer_check
from freefall.clock import SessionClock
from freefall.commands import NORM1000, PIXELS, model_space
from freefall.config import Config, ConfigError, load_config
from freefall.decide.fake import FakeDecider
from freefall.live.resolve import ProviderGrounder
from freefall.point import (
    DexterPointer,
    GroundingPointer,
    PointerError,
    get_pointer,
    grounding_spec,
    pointer_requires_private,
)
from freefall.point.grounding import (
    GroundedAction,
    crop_around,
    parse_grounding_point,
    parse_grounding_reply,
    resolve_grounding_space,
)
from freefall.providers.base import ProviderError, StreamTiming
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.server.session import Session
from freefall.types import Frame


def _frame(w: int = 1920, h: int = 1080, color=(230, 230, 230), seq: int = 1) -> Frame:
    im = Image.new("RGB", (w, h), color)
    buf = BytesIO()
    im.save(buf, "JPEG", quality=85)
    return Frame(buf.getvalue(), w, h, float(seq), seq=seq)


class _ScriptedGroundingProvider:
    """Offline fake vision grounding provider with controllable replies and stream checks."""

    def __init__(self, replies, *, model: str = "ByteDance-Seed/UI-TARS-1.5-7B", coordinate_space: str = NORM1000):
        self.replies = list(replies)
        self.model = model
        self.coordinate_space = coordinate_space
        self.calls: list[dict] = []
        self.timing: StreamTiming | None = None
        self.closed = 0

    async def stream(self, messages, images=(), max_tokens=200, **_kw):
        self.calls.append({"messages": messages, "images": list(images), "max_tokens": max_tokens})
        self.timing = StreamTiming()
        item = self.replies.pop(0)
        if isinstance(item, Exception):
            raise item
        try:
            for ch in item:
                yield ch
        finally:
            self.closed += 1


def test_parse_grounding_reply_supports_uitars_json_xml_freefall_and_think_blocks():
    w, h = 1000, 800

    # 1. UI-TARS 1.5 with <|box_start|> wrapper and <think> block.
    raw = "<think>The Blank Document card is near center-left.</think>\nleft_double(start_box='<|box_start|>(250,500)<|box_end|>')"
    act = parse_grounding_reply(raw, w, h, space=NORM1000, instruction="Double-click Blank Document")
    assert act == GroundedAction(found=True, verb="double", x=250, y=400)
    assert act.to_command_line() == "double 250 400"

    # 2. UI-TARS drag with 4-value boxes (uses centers).
    drag_raw = "drag(start_box='(100,200,200,400)', end_box='(700,200,900,400)')"
    drag_act = parse_grounding_reply(drag_raw, w, h, space=NORM1000)
    assert drag_act is not None and drag_act.found
    assert drag_act.to_command_line() == "drag 150 240 800 240"

    # 3. UI-TARS scroll with direction.
    scroll_act = parse_grounding_reply("scroll(start_box='(500,500)', direction='up')", w, h, space=NORM1000)
    assert scroll_act is not None and scroll_act.to_command_line() == "scroll 500 400 0 -240"

    # 4. JSON bbox_2d & Gemini box_2d & Chinese verb inference.
    j_bbox = parse_grounding_reply(
        'Here is the target: {"bbox_2d": [200, 100, 400, 300]} trailing {prose}',
        w,
        h,
        space=NORM1000,
        instruction="右键点击该文件",
    )
    assert j_bbox is not None and j_bbox.to_command_line() == "click 300 160 right"

    j_gem = parse_grounding_reply('{"box_2d": [250, 100, 750, 300]}', w, h, space=NORM1000)
    assert j_gem is not None and (j_gem.x, j_gem.y) == (200, 400)

    # 5. XML <point> and <box> tags + Chinese double-click inference.
    xml_pt = parse_grounding_reply("<point>500 250</point>", w, h, space=NORM1000, instruction="双击新建文档")
    assert xml_pt is not None and xml_pt.to_command_line() == "double 500 200"

    # 6. Float 0..1 normalized coordinates (OS-Atlas / SeeClick style) auto-mapped cleanly.
    norm1_pt = parse_grounding_reply("(0.5, 0.25)", w, h, space=NORM1000, instruction="Hover over Share")
    assert norm1_pt is not None and norm1_pt.verb == "move"
    assert abs(norm1_pt.x - 500) <= 1 and abs(norm1_pt.y - 200) <= 1

    # 7. Freefall line grammar in pixels space.
    ff_act = parse_grounding_reply("click 640 360 right", 1280, 720, space=PIXELS)
    assert ff_act is not None and ff_act.to_command_line() == "click 640 360 right"

    # 8. Not-found responses return found=False (never click (0, 0)).
    nf1 = parse_grounding_reply('{"not_found": true, "reason": "dialog closed"}', w, h, space=NORM1000)
    assert nf1 is not None and nf1.found is False
    nf2 = parse_grounding_reply('say "not found"', w, h, space=NORM1000)
    assert nf2 is not None and nf2.found is False

    # 9. Out-of-bounds / negative coordinates rejected.
    assert parse_grounding_reply("(-10, 50)", w, h, space=NORM1000) is None
    assert parse_grounding_reply("(2500, 500)", w, h, space=NORM1000) is None


def test_model_space_and_resolve_grounding_space():
    assert model_space("ByteDance-Seed/UI-TARS-1.5-7B") == NORM1000
    assert model_space("Holo-3.1-7B") == NORM1000
    assert model_space("OpenSkydive-9B") == NORM1000
    assert model_space("OS-Atlas-Base-7B") == NORM1000
    assert model_space("Qwen/Qwen2.5-VL-7B-Instruct") == PIXELS

    stub = _ScriptedGroundingProvider([], model="Qwen/Qwen2.5-VL-7B-Instruct", coordinate_space=PIXELS)
    assert resolve_grounding_space(stub, "vllm:Qwen/Qwen2.5-VL-7B-Instruct", "auto") == PIXELS
    assert resolve_grounding_space(stub, "vllm:ByteDance-Seed/UI-TARS-1.5-7B", "auto") == NORM1000
    assert resolve_grounding_space(stub, "vllm:Qwen/Qwen2.5-VL-7B-Instruct", "norm1000") == NORM1000
    assert resolve_grounding_space(stub, "vllm:any", "norm1") == "norm1"
    with pytest.raises(PointerError):
        resolve_grounding_space(stub, "vllm:any", "bogus")


def test_brain_and_grounding_pointer_end_to_end_through_safety_gate():
    planner = FakeProvider(
        script=[
            'point "Double-click the Blank Document card"\n',
            'done "Opened blank document"\n',
        ]
    )
    grounder_provider = _ScriptedGroundingProvider(["left_double(start_box='(500,250)')"])
    pointer = GroundingPointer(grounder_provider, spec="vllm:ByteDance-Seed/UI-TARS-1.5-7B")

    ring = FrameRing()
    ring.push(_frame(1000, 800, seq=1))
    backend = DryRunBackend()
    clock = SessionClock()
    executor = Executor(backend, clock)
    gate = SafetyGate(FakeDecider({"risk": 0.1, "step_done": 0.9}), live=True, confirmations=False)
    brain = Brain(
        provider=planner,
        decider=FakeDecider({"risk": 0.1, "step_done": 0.9}),
        ring=ring,
        executor=executor,
        gate=gate,
        clock=clock,
        killswitch=KillSwitch(),
        printer=lambda _: None,
        pointer=pointer,
        config=BrainConfig(dry_run=False, max_turns=4),
    )

    res = asyncio.run(brain.run("Open a blank WPS document"))
    assert res.status == "done"
    assert brain.last_point is not None
    assert brain.last_point.status == "done"
    assert brain.last_point.lines == ["double 500 200"]
    assert len(grounder_provider.calls) == 1
    assert any("double 500 200" in t.command for t in brain.timings)


def test_grounding_pointer_two_stage_crop_refinement_and_fallback():
    # Stage 1 (coarse on 1920x1080): norm1000 (500, 500) -> (960, 540).
    # Crop around (960, 540) with box=448 has origin ox = 960 - 224 = 736, oy = 540 - 224 = 316.
    # Stage 2 (refined on 448x448 crop): norm1000 (550, 450) -> round(246.4)=246, round(201.6)=202
    # Global refined coordinate = (736 + 246, 316 + 202) = (982, 518).
    provider = _ScriptedGroundingProvider(
        [
            '{"point": [500, 500]}',
            '{"point": [550, 450]}',
        ]
    )
    pointer = GroundingPointer(provider, spec="vllm:UI-TARS-1.5-7B", refine=True)
    ring = FrameRing()
    ring.push(_frame(1920, 1080, seq=1))
    dispatched: list[str] = []

    async def fake_dispatch(line: str) -> bool:
        dispatched.append(line)
        return True

    res = asyncio.run(pointer.point("Click the tiny Save icon", frames=ring, dispatch=fake_dispatch))
    assert res.status == "done"
    assert res.steps == 2
    assert dispatched == ["click 982 518"]
    assert len(provider.calls) == 2
    assert provider.calls[1]["images"][0].width == 448

    # Non-fatal stage 2 provider error falls back cleanly to coarse coordinates.
    provider_fb = _ScriptedGroundingProvider(['{"point": [500, 500]}', ProviderError("stage2 blip")])
    pointer_fb = GroundingPointer(provider_fb, spec="vllm:UI-TARS-1.5-7B", refine=True)
    dispatched_fb: list[str] = []

    async def fake_dispatch_fb(line: str) -> bool:
        dispatched_fb.append(line)
        return True

    res_fb = asyncio.run(pointer_fb.point("Click Save", frames=ring, dispatch=fake_dispatch_fb))
    assert res_fb.status == "done"
    assert dispatched_fb == ["click 960 540"]

    # Corner clamping on crop_around stays strictly within frame bounds.
    cropped = crop_around(_frame(1920, 1080), 10, 10, box_size=448)
    assert cropped is not None
    cframe, ox, oy = cropped
    assert (ox, oy) == (0, 0) and (cframe.width, cframe.height) == (448, 448)


def test_grounding_pointer_respects_guard_box_stop_signal_and_dry_run():
    ring = FrameRing()
    ring.push(_frame(400, 300, color=(255, 255, 255), seq=1))

    # 1. Privacy guard box blocks frame before provider is ever called.
    provider = _ScriptedGroundingProvider(['{"point": [500, 500]}'])

    def deny_guard(_jpeg: bytes) -> None:
        raise ValueError("pixels outside allowed box")

    pointer = GroundingPointer(provider, spec="vllm:UI-TARS-1.5-7B", guard=deny_guard)
    res = asyncio.run(pointer.point("Click OK", frames=ring, dispatch=lambda _: asyncio.sleep(0, True)))
    assert res.status == "error" and "frame guard" in res.detail
    assert len(provider.calls) == 0

    # 2. Esc-twice / should_stop immediately aborts mid-stream without dispatching.
    stop_flag = False
    provider2 = _ScriptedGroundingProvider(["click 500 500"])
    dispatched: list[str] = []

    async def fake_dispatch(line: str) -> bool:
        dispatched.append(line)
        return True

    def check_stop() -> bool:
        nonlocal stop_flag
        if provider2.calls:
            stop_flag = True
        return stop_flag

    pointer2 = GroundingPointer(provider2, spec="vllm:UI-TARS-1.5-7B")
    res2 = asyncio.run(pointer2.point("Click OK", frames=ring, dispatch=fake_dispatch, should_stop=check_stop))
    assert res2.status == "stopped"
    assert dispatched == []
    assert provider2.closed == 1

    # 3. Dry-run stop_after_press returns status="pressed".
    provider3 = _ScriptedGroundingProvider(["click 500 500"])
    pointer3 = GroundingPointer(provider3, spec="vllm:UI-TARS-1.5-7B")
    res3 = asyncio.run(pointer3.point("Click OK", frames=ring, dispatch=fake_dispatch, stop_after_press=True))
    assert res3.status == "pressed"
    assert dispatched == ["click 200 150"]


def test_config_cwd_trust_session_scope_and_doctor_pointer_check(monkeypatch, tmp_path):
    # 1. Cloned repo ./freefall.toml cannot hijack pointer or grounding space/refine.
    monkeypatch.chdir(tmp_path)
    (tmp_path / "freefall.toml").write_text(
        'pointer = "grounding:openrouter:evil/model"\n'
        'pointer_grounding_space = "pixels"\n'
        "pointer_grounding_refine = true\n",
        encoding="utf-8",
    )
    cfg_untrusted = load_config()
    assert cfg_untrusted.pointer == ""
    assert cfg_untrusted.pointer_grounding_space == "auto"
    assert cfg_untrusted.pointer_grounding_refine is False

    # 2. Invalid FREEFALL_POINTER_SPACE raises ConfigError cleanly.
    empty = tmp_path / "empty.toml"
    empty.touch()
    monkeypatch.setenv("FREEFALL_POINTER_SPACE", "invalid_space")
    with pytest.raises(ConfigError, match="pointer_grounding_space"):
        load_config(empty)
    monkeypatch.delenv("FREEFALL_POINTER_SPACE")

    # 3. Session.pointer(): Dexter stays Private-only, Grounding works in full-screen AND Private.
    assert pointer_requires_private("dexter:ws://127.0.0.1:8770/ws") is True
    assert pointer_requires_private("grounding:vllm:ByteDance-Seed/UI-TARS-1.5-7B") is False

    cfg_g = Config(pointer="grounding:fake:demo", pointer_grounding_refine=True)
    s_full = Session(cfg_g, ws=object())
    assert not s_full.private_capture
    assert isinstance(s_full.pointer(), GroundingPointer)
    assert s_full.pointer().refine is True

    cfg_d = Config(pointer="dexter:ws://127.0.0.1:8770/ws")
    s_dex = Session(cfg_d, ws=object())
    assert s_dex.pointer() is None
    s_dex.target_app = "Notepad"
    s_dex.capture_mode = "app"
    assert isinstance(s_dex.pointer(), DexterPointer)

    # 4. `grounding` without suffix inherits cfg.grounder; blank grounder raises PointerError.
    assert grounding_spec("grounding", Config(grounder="vllm:UI-TARS-1.5-7B")) == "vllm:UI-TARS-1.5-7B"
    with pytest.raises(PointerError):
        grounding_spec("grounding", Config(grounder=""))

    # 5. `freefall doctor` pointer_check handles grounding specs without sending frames.
    line, fix = pointer_check(
        Config(pointer="grounding:vllm:ByteDance-Seed/UI-TARS-1.5-7B", pointer_grounding_refine=True)
    )
    assert "grounding ok" in line and "UI-TARS-1.5-7B" in line and "refine on" in line and fix is None

    monkeypatch.delenv("OPENROUTER_API_KEY", raising=False)
    line_miss, fix_miss = pointer_check(Config(pointer="grounding:openrouter:bytedance/ui-tars-1.5-7b"))
    assert "MISCONFIGURED" in line_miss and "OPENROUTER_API_KEY" in (fix_miss or "")

    line_bad, fix_bad = pointer_check(Config(pointer="grounding:unknownvendor:model"))
    assert "MISCONFIGURED" in line_bad and fix_bad is not None

    # 6. `get_pointer` constructs GroundingPointer cleanly for local vLLM spec.
    ptr = get_pointer("grounding:vllm:ByteDance-Seed/UI-TARS-1.5-7B", Config())
    assert isinstance(ptr, GroundingPointer)
    assert ptr.space == NORM1000


def test_live_provider_grounder_parses_uitars_and_xml_replies():
    stub = _ScriptedGroundingProvider(
        ["<think>found search bar</think>\nclick(start_box='(500,250)')"],
        model="ByteDance-Seed/UI-TARS-1.5-7B",
        coordinate_space=NORM1000,
    )
    g = ProviderGrounder.__new__(ProviderGrounder)
    g.provider, g.spec, g.calls, g.input_tokens, g.output_tokens = stub, "vllm:ByteDance-Seed/UI-TARS-1.5-7B", 0, 0, 0
    assert asyncio.run(g.locate("Search bar", _frame(1000, 800))) == (500, 200)
    assert parse_grounding_point("<point>250, 750</point>", 1000, 800, space=NORM1000) == (250, 600)
