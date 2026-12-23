"""GroundingPointer: a pointer lane backed by any GUI grounding vision model.

Decouples high-level task planning from visual pixel localization: the planner
(any strong reasoning model) emits ``point "Click the Blank Document card"``
and this lane sends the latest screenshot to a dedicated GUI grounding model
(such as UI-TARS-1.5-7B, Holo, OpenSkydive-9B, OS-Atlas, Qwen3-VL, Qwen2.5-VL,
or Gemini computer-use) served via vLLM, Ollama, LM Studio, OpenRouter, or any
Freefall vision provider.

The grounding model's reply is translated into ordinary Freefall command lines
(``click``, ``double``, ``drag``, ``scroll``, ``move``) that flow through the
same safety gate, confirmations, dry-run mode, and ``Esc`` twice kill switch
as planner-authored lines.
"""

from __future__ import annotations

import asyncio
import json
import math
import re
import time
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from io import BytesIO

from PIL import Image

from ..commands import GRID, NORM1000, PIXELS, POINTER, Command, coordinate_space, grid_to_frame, parse_line
from ..providers.base import Message, Provider, ProviderError
from ..types import Frame
from .dexter import PointResult, PointerError

GROUNDING_SPACES = ("auto", "norm1000", "pixels", "norm1")
DEFAULT_SCROLL_PX = 240  # ~6 wheel lines for a single `scroll` step
REFINE_MIN_EDGE = 1200
REFINE_CROP_SIZE = 448

_THINK_BLOCK = re.compile(r"<think>.*?</think>", re.IGNORECASE | re.DOTALL)
_THINK_UNCLOSED = re.compile(r"<think>.*$", re.IGNORECASE | re.DOTALL)
_BOX_TOKENS = re.compile(r"<\|box_start\|>|<\|box_end\|>|<\|object_ref_start\|>|<\|object_ref_end\|>")
_NOT_FOUND_RE = re.compile(
    r'\b(?:not[_\s-]?found|not\s+visible|cannot\s+find|can\'t\s+find|unable\s+to\s+locate|absent)\b|say\s+"not\s+found"',
    re.IGNORECASE,
)

# UI-TARS / GUI-agent function-call head, e.g.:
#   click(start_box='(412,238)')
#   left_double(start_box='<|box_start|>(412,238)<|box_end|>')
#   drag(start_box='(100,200,200,400)', end_box='(700,200,900,400)')
#   scroll(start_box='(500,500)', direction='down')
_UITARS_FN_RE = re.compile(
    r"\b(?P<fn>click|left_single|left_double|double_click|double|right_single|right_click|"
    r"middle_click|hover|move|drag|scroll)\s*\(",
    re.IGNORECASE,
)
_NUM_RE = r"-?\d+(?:\.\d+)?"
_NAMED_BOX_RE = re.compile(
    rf"(?P<key>start_box|end_box|point|box)\s*=\s*['\"]?\s*[\(\[]?\s*(?P<nums>{_NUM_RE}(?:\s*[, ]\s*{_NUM_RE}){{1,3}})\s*[\)\]]?\s*['\"]?",
    re.IGNORECASE,
)
_DIR_RE = re.compile(r"direction\s*=\s*['\"]?(up|down|left|right)['\"]?", re.IGNORECASE)
_XML_POINT_RE = re.compile(
    rf"<point[^>]*>\s*\(?\s*({_NUM_RE})\s*[, ]\s*({_NUM_RE})\s*\)?\s*</point>",
    re.IGNORECASE,
)
_XML_BOX_RE = re.compile(
    rf"<(?:box|bbox)[^>]*>\s*\(?\s*({_NUM_RE})\s*[, ]\s*({_NUM_RE})\s*[, ]\s*({_NUM_RE})\s*[, ]\s*({_NUM_RE})\s*\)?\s*</(?:box|bbox)>",
    re.IGNORECASE,
)
_BARE_PAIR_RE = re.compile(rf"[\(\[]\s*({_NUM_RE})\s*,\s*({_NUM_RE})\s*[\)\]]")

# Model-name patterns known to output 0..1000 normalized grounding grids.
_NORM1000_MODEL_RE = re.compile(
    r"(?:ui-?tars|holo|openskydive|os-?atlas|qwen3(?:\.\d+)?|qwen4|gemini)",
    re.IGNORECASE,
)
_PIXELS_MODEL_RE = re.compile(r"(?:qwen2(?:\.5)?-vl)", re.IGNORECASE)


@dataclass(frozen=True)
class GroundedAction:
    """Normalized grounding outcome before or after pixel mapping."""

    found: bool
    verb: str = "click"  # click | double | right | middle | move | drag | scroll
    x: int = 0
    y: int = 0
    x2: int | None = None
    y2: int | None = None
    dx: int = 0
    dy: int = 0
    reason: str = ""

    def to_command_line(self) -> str:
        if self.verb == "double":
            return f"double {self.x} {self.y}"
        if self.verb == "right":
            return f"click {self.x} {self.y} right"
        if self.verb == "middle":
            return f"click {self.x} {self.y} middle"
        if self.verb == "move":
            return f"move {self.x} {self.y}"
        if self.verb == "drag" and self.x2 is not None and self.y2 is not None:
            return f"drag {self.x} {self.y} {self.x2} {self.y2}"
        if self.verb == "scroll":
            return f"scroll {self.x} {self.y} {self.dx} {self.dy}"
        return f"click {self.x} {self.y}"


def strip_thinking(text: str) -> str:
    """Strip inline `<think>...</think>` blocks and UI-TARS box wrapper tokens."""
    cleaned = _THINK_BLOCK.sub("", text or "")
    cleaned = _THINK_UNCLOSED.sub("", cleaned)
    cleaned = _BOX_TOKENS.sub("", cleaned)
    return cleaned.strip()


def resolve_grounding_space(provider: object, model_spec: str = "", override: str = "auto") -> str:
    """Pick the coordinate space expected from a grounding model (`norm1000`, `pixels`, `norm1`)."""
    ov = (override or "auto").strip().lower()
    if ov != "auto":
        if ov not in GROUNDING_SPACES:
            raise PointerError(f"unknown grounding coordinate space {override!r} (use {', '.join(GROUNDING_SPACES)})")
        return ov
    model_id = (model_spec or getattr(provider, "model", "") or getattr(provider, "name", "") or "").lower()
    tail = model_id.rsplit("/", 1)[-1]
    if _PIXELS_MODEL_RE.search(tail):
        return PIXELS
    if _NORM1000_MODEL_RE.search(tail) or _NORM1000_MODEL_RE.search(model_id):
        return NORM1000
    try:
        return coordinate_space(provider)
    except Exception:
        return PIXELS


def infer_action_from_instruction(instruction: str) -> tuple[str, int, int]:
    """Infer `(verb, dx, dy)` from the planner's natural-language point instruction."""
    low = (instruction or "").strip().lower()
    if any(k in low for k in ("double-click", "double click", "doubleclick", "dblclick", "双击")):
        return ("double", 0, 0)
    if any(k in low for k in ("right-click", "right click", "rightclick", "context menu", "右键")):
        return ("right", 0, 0)
    if any(k in low for k in ("middle-click", "middle click", "中键")):
        return ("middle", 0, 0)
    if any(k in low for k in ("scroll down", "scroll bottom", "向下滚", "往下滚", "往下滑")):
        return ("scroll", 0, DEFAULT_SCROLL_PX)
    if any(k in low for k in ("scroll up", "scroll top", "向上滚", "往上滚", "往上滑")):
        return ("scroll", 0, -DEFAULT_SCROLL_PX)
    if any(k in low for k in ("scroll left", "向左滚", "往左滑")):
        return ("scroll", -DEFAULT_SCROLL_PX, 0)
    if any(k in low for k in ("scroll right", "向右滚", "往右滑")):
        return ("scroll", DEFAULT_SCROLL_PX, 0)
    if any(k in low for k in ("hover", "move to", "move cursor", "move mouse", "point at", "悬停", "移动鼠标到")):
        return ("move", 0, 0)
    return ("click", 0, 0)


def _scroll_delta(direction: str) -> tuple[int, int]:
    d = direction.strip().lower()
    if d == "up":
        return (0, -DEFAULT_SCROLL_PX)
    if d == "left":
        return (-DEFAULT_SCROLL_PX, 0)
    if d == "right":
        return (DEFAULT_SCROLL_PX, 0)
    return (0, DEFAULT_SCROLL_PX)


def map_coordinate(
    x: float,
    y: float,
    width: int,
    height: int,
    space: str,
    *,
    allow_norm1_auto: bool = True,
) -> tuple[int, int] | None:
    """Map model coordinates `(x, y)` in `space` to clamped frame pixels `(px, py)`."""
    if width <= 0 or height <= 0:
        return None
    if not (math.isfinite(x) and math.isfinite(y)) or x < 0.0 or y < 0.0:
        return None
    eff = space
    if allow_norm1_auto and space != "norm1":
        # Models like OS-Atlas / SeeClick sometimes emit 0.0..1.0 float ratios even when asked for 0..1000.
        if 0.0 < x <= 1.0 and 0.0 < y <= 1.0 and (x != int(x) or y != int(y)):
            eff = "norm1"
    if eff == "norm1":
        if x > 1.05 or y > 1.05:
            return None
        px = round(min(x, 1.0) * (width - 1))
        py = round(min(y, 1.0) * (height - 1))
        return (max(0, min(width - 1, px)), max(0, min(height - 1, py)))
    if eff == NORM1000:
        if x > GRID + 50 or y > GRID + 50:
            return None
        px = round(min(x, float(GRID)) * width / float(GRID))
        py = round(min(y, float(GRID)) * height / float(GRID))
        return (max(0, min(width - 1, px)), max(0, min(height - 1, py)))
    # Pixels space: accept up to a tiny rounding overhang and clamp to valid frame bounds.
    if x > width + 8 or y > height + 8:
        return None
    return (max(0, min(width - 1, round(x))), max(0, min(height - 1, round(y))))


def _nums_to_point(nums: list[float]) -> tuple[float, float] | None:
    if len(nums) == 2:
        return (nums[0], nums[1])
    if len(nums) == 4:
        return ((nums[0] + nums[2]) / 2.0, (nums[1] + nums[3]) / 2.0)
    return None


def _extract_json_objects(text: str) -> list[dict]:
    dec = json.JSONDecoder()
    found: list[dict] = []
    idx = 0
    while idx < len(text):
        pos = text.find("{", idx)
        if pos == -1:
            break
        try:
            obj, end = dec.raw_decode(text, pos)
        except json.JSONDecodeError:
            idx = pos + 1
            continue
        if isinstance(obj, dict):
            found.append(obj)
        idx = max(end, pos + 1)
    return found


def _parse_json_action(
    text: str, width: int, height: int, space: str, default_verb: str, default_dx: int, default_dy: int
) -> GroundedAction | None:
    for obj in _extract_json_objects(text):
        if obj.get("not_found") is True or obj.get("found") is False:
            return GroundedAction(found=False, reason=str(obj.get("reason") or "not found"))
        raw_action = str(obj.get("action") or obj.get("verb") or "").strip().lower()
        verb, dx, dy = default_verb, default_dx, default_dy
        if raw_action in ("click", "left_single", "left_click"):
            verb = "click"
        elif raw_action in ("double", "double_click", "left_double"):
            verb = "double"
        elif raw_action in ("right", "right_click", "right_single"):
            verb = "right"
        elif raw_action in ("middle", "middle_click"):
            verb = "middle"
        elif raw_action in ("move", "hover"):
            verb = "move"
        elif raw_action == "drag":
            verb = "drag"
        elif raw_action == "scroll":
            verb = "scroll"
            if "direction" in obj:
                dx, dy = _scroll_delta(str(obj["direction"]))

        # Drag with start + end pairs.
        if isinstance(obj.get("start"), (list, tuple)) and isinstance(obj.get("end"), (list, tuple)):
            try:
                p1 = _nums_to_point([float(v) for v in obj["start"]])
                p2 = _nums_to_point([float(v) for v in obj["end"]])
            except (TypeError, ValueError):
                p1 = p2 = None
            if p1 and p2:
                m1 = map_coordinate(p1[0], p1[1], width, height, space)
                m2 = map_coordinate(p2[0], p2[1], width, height, space)
                if m1 and m2:
                    return GroundedAction(found=True, verb="drag", x=m1[0], y=m1[1], x2=m2[0], y2=m2[1])

        # Single point / bbox keys.
        pt: tuple[float, float] | None = None
        for key in ("point", "coordinates", "coord", "xy"):
            val = obj.get(key)
            if isinstance(val, (list, tuple)) and len(val) in (2, 4):
                try:
                    pt = _nums_to_point([float(v) for v in val])
                except (TypeError, ValueError):
                    pt = None
                if pt:
                    break
        if pt is None and "x" in obj and "y" in obj:
            try:
                pt = (float(obj["x"]), float(obj["y"]))
            except (TypeError, ValueError):
                pt = None
        if pt is None:
            for bkey in ("bbox_2d", "bbox", "box"):
                val = obj.get(bkey)
                if isinstance(val, (list, tuple)) and len(val) == 4:
                    try:
                        pt = _nums_to_point([float(v) for v in val])
                    except (TypeError, ValueError):
                        pt = None
                    if pt:
                        break
        if pt is None and isinstance(obj.get("box_2d"), (list, tuple)) and len(obj["box_2d"]) == 4:
            # Gemini `box_2d` convention is [ymin, xmin, ymax, xmax] on 0..1000.
            try:
                y1, x1, y2, x2 = (float(v) for v in obj["box_2d"])
                pt = ((x1 + x2) / 2.0, (y1 + y2) / 2.0)
            except (TypeError, ValueError):
                pt = None
        if pt is not None:
            mapped = map_coordinate(pt[0], pt[1], width, height, space)
            if mapped:
                return GroundedAction(found=True, verb=verb, x=mapped[0], y=mapped[1], dx=dx, dy=dy)
    return None


def _extract_uitars_call(text: str) -> tuple[str, str] | None:
    """Find the first UI-TARS function call with balanced parentheses (handles nested `start_box='(x,y)'`)."""
    for m in _UITARS_FN_RE.finditer(text):
        fn = m.group("fn").lower()
        start = m.end()
        depth = 1
        in_quote: str | None = None
        limit = min(len(text), start + 400)
        i = start
        while i < limit:
            ch = text[i]
            if in_quote:
                if ch == in_quote:
                    in_quote = None
            elif ch in ("'", '"'):
                in_quote = ch
            elif ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    return (fn, text[start:i])
            elif ch == "\n":
                break
            i += 1
    return None


def _parse_uitars_call(
    text: str, width: int, height: int, space: str, default_dx: int, default_dy: int
) -> GroundedAction | None:
    extracted = _extract_uitars_call(text)
    if extracted is None:
        return None
    fn, args = extracted
    named: dict[str, tuple[float, float]] = {}
    for bm in _NAMED_BOX_RE.finditer(args):
        nums = [float(v) for v in re.findall(_NUM_RE, bm.group("nums"))]
        pt = _nums_to_point(nums)
        if pt is not None:
            named[bm.group("key").lower()] = pt
    if not named:
        # Positional fallback: click(412, 238) or click((412, 238))
        nums = [float(v) for v in re.findall(_NUM_RE, args)]
        if fn == "drag" and len(nums) == 4:
            p1 = map_coordinate(nums[0], nums[1], width, height, space)
            p2 = map_coordinate(nums[2], nums[3], width, height, space)
            if p1 and p2:
                return GroundedAction(found=True, verb="drag", x=p1[0], y=p1[1], x2=p2[0], y2=p2[1])
        pt = _nums_to_point(nums[:4] if len(nums) >= 4 else nums[:2])
        if pt is not None:
            named["start_box"] = pt

    start = named.get("start_box") or named.get("point") or named.get("box")
    if start is None:
        return None
    p1 = map_coordinate(start[0], start[1], width, height, space)
    if p1 is None:
        return None

    if fn == "drag":
        end = named.get("end_box")
        if end is None:
            return None
        p2 = map_coordinate(end[0], end[1], width, height, space)
        if p2 is None:
            return None
        return GroundedAction(found=True, verb="drag", x=p1[0], y=p1[1], x2=p2[0], y2=p2[1])

    if fn == "scroll":
        dm = _DIR_RE.search(args)
        dx, dy = _scroll_delta(dm.group(1)) if dm else (default_dx or 0, default_dy or DEFAULT_SCROLL_PX)
        return GroundedAction(found=True, verb="scroll", x=p1[0], y=p1[1], dx=dx, dy=dy)

    verb_map = {
        "click": "click",
        "left_single": "click",
        "left_double": "double",
        "double_click": "double",
        "double": "double",
        "right_single": "right",
        "right_click": "right",
        "middle_click": "middle",
        "hover": "move",
        "move": "move",
    }
    return GroundedAction(found=True, verb=verb_map.get(fn, "click"), x=p1[0], y=p1[1])


def _parse_freefall_line(text: str, width: int, height: int, space: str) -> GroundedAction | None:
    for line in text.splitlines():
        if space == NORM1000:
            parsed = parse_line(line, width=GRID + 1, height=GRID + 1)
            if isinstance(parsed, Command):
                parsed = grid_to_frame(parsed, width, height)
        else:
            parsed = parse_line(line, width=width, height=height)
        if not isinstance(parsed, Command) or parsed.verb not in POINTER:
            continue
        a = parsed.args
        if parsed.verb == "drag" and {"x1", "y1", "x2", "y2"} <= a.keys():
            return GroundedAction(
                found=True, verb="drag", x=int(a["x1"]), y=int(a["y1"]), x2=int(a["x2"]), y2=int(a["y2"])
            )
        if parsed.verb == "scroll" and {"x", "y", "dx", "dy"} <= a.keys():
            return GroundedAction(
                found=True, verb="scroll", x=int(a["x"]), y=int(a["y"]), dx=int(a["dx"]), dy=int(a["dy"])
            )
        if "x" in a and "y" in a:
            verb = parsed.verb
            if verb == "click":
                btn = str(a.get("button", "left")).lower()
                if btn == "right":
                    verb = "right"
                elif btn == "middle":
                    verb = "middle"
            return GroundedAction(found=True, verb=verb, x=int(a["x"]), y=int(a["y"]))
    return None


def parse_grounding_reply(
    raw: str,
    width: int,
    height: int,
    *,
    space: str = NORM1000,
    instruction: str = "",
) -> GroundedAction | None:
    """Parse any common GUI grounding model reply into a frame-pixel [`GroundedAction`].

    Supports Freefall lines, UI-TARS calls, JSON objects, `<point>`/`<box>` XML
    tags, and bare `(x, y)` / `[x, y]` coordinate pairs.
    """
    text = strip_thinking(raw)
    if not text:
        return None
    default_verb, default_dx, default_dy = infer_action_from_instruction(instruction)

    # 1. Structured JSON (handles explicit `{"not_found": true}` and rich point/bbox/drag payloads).
    if "{" in text:
        res = _parse_json_action(text, width, height, space, default_verb, default_dx, default_dy)
        if res is not None:
            return res

    # 2. UI-TARS / function-call syntax (`click(start_box='(412,238)')`, `drag(...)`, etc.).
    res = _parse_uitars_call(text, width, height, space, default_dx, default_dy)
    if res is not None:
        return res

    # 3. Standard Freefall line grammar (`click X Y`, `double X Y`, `drag ...`, `scroll ...`).
    res = _parse_freefall_line(text, width, height, space)
    if res is not None:
        return res

    # 4. XML `<point>x y</point>` or `<box>x1 y1 x2 y2</box>` tags.
    pm = _XML_POINT_RE.search(text)
    if pm:
        mapped = map_coordinate(float(pm.group(1)), float(pm.group(2)), width, height, space)
        if mapped:
            return GroundedAction(found=True, verb=default_verb, x=mapped[0], y=mapped[1], dx=default_dx, dy=default_dy)
    bm = _XML_BOX_RE.search(text)
    if bm:
        cx = (float(bm.group(1)) + float(bm.group(3))) / 2.0
        cy = (float(bm.group(2)) + float(bm.group(4))) / 2.0
        mapped = map_coordinate(cx, cy, width, height, space)
        if mapped:
            return GroundedAction(found=True, verb=default_verb, x=mapped[0], y=mapped[1], dx=default_dx, dy=default_dy)

    # 5. Explicit not-found / impossible response before falling back to bare tuples.
    if _NOT_FOUND_RE.search(text):
        return GroundedAction(found=False, reason="target not visible")

    # 6. Bare `(x, y)` or `[x, y]` coordinate pair.
    pair = _BARE_PAIR_RE.search(text)
    if pair:
        mapped = map_coordinate(float(pair.group(1)), float(pair.group(2)), width, height, space)
        if mapped:
            return GroundedAction(found=True, verb=default_verb, x=mapped[0], y=mapped[1], dx=default_dx, dy=default_dy)

    return None


def parse_grounding_point(
    raw: str,
    width: int,
    height: int,
    *,
    space: str = NORM1000,
    instruction: str = "",
) -> tuple[int, int] | None:
    """Convenience helper returning `(x, y)` in frame pixels, or `None` if not found."""
    act = parse_grounding_reply(raw, width, height, space=space, instruction=instruction)
    if act is None or not act.found:
        return None
    return (act.x, act.y)


def crop_around(frame: Frame, x: int, y: int, box_size: int = REFINE_CROP_SIZE) -> tuple[Frame, int, int] | None:
    """Crop a crisp 1:1 local window around `(x, y)` for coarse-to-fine grounding refinement."""
    if frame.width <= 0 or frame.height <= 0:
        return None
    cw = min(box_size, frame.width)
    ch = min(box_size, frame.height)
    ox = max(0, min(frame.width - cw, x - cw // 2))
    oy = max(0, min(frame.height - ch, y - ch // 2))
    try:
        with Image.open(BytesIO(frame.jpeg)) as im:
            crop = im.crop((ox, oy, ox + cw, oy + ch)).convert("RGB")
            buf = BytesIO()
            crop.save(buf, "JPEG", quality=90)
    except Exception:
        return None
    return (
        Frame(jpeg=buf.getvalue(), width=cw, height=ch, t=frame.t, seq=frame.seq, display=frame.display),
        ox,
        oy,
    )


def _grounding_messages(instruction: str, frame: Frame, space: str, *, refined: bool = False) -> list[Message]:
    if space == NORM1000:
        units = f"normalized 0-{GRID} coordinates (0 0 top-left, {GRID} {GRID} bottom-right)"
    elif space == "norm1":
        units = "normalized 0.0-1.0 coordinates (0.0 0.0 top-left, 1.0 1.0 bottom-right)"
    else:
        units = f"screenshot pixel coordinates (image is {frame.width}x{frame.height})"
    scope_note = "This is a zoomed-in crop around the target. " if refined else ""
    prompt = (
        f"{scope_note}Target instruction: {instruction}\n"
        f"Locate the exact target center using {units}.\n"
        "Reply with ONE line only: `click X Y`, `double X Y`, `click X Y right`, `move X Y`, "
        '`drag X1 Y1 X2 Y2`, `scroll X Y DX DY`, or `{"point": [X, Y]}`, '
        'or `{"not_found": true}` if the target is not visible.'
    )
    return [
        Message(
            "system",
            "You are a precise GUI visual grounding model. Return only the target action or coordinates, no prose.",
        ),
        Message("user", prompt),
    ]


class GroundingPointer:
    """Pointer lane backed by any vision/grounding `Provider` (UI-TARS, Holo, Qwen-VL, Gemini, etc.)."""

    def __init__(
        self,
        provider: Provider,
        *,
        spec: str,
        space: str = "auto",
        max_seconds: float = 20.0,
        refine: bool = False,
        guard: Callable[[bytes], None] | None = None,
    ) -> None:
        self.provider = provider
        self.spec = spec
        self.name = f"grounding:{spec}"
        self.space = resolve_grounding_space(provider, spec, space)
        self.max_seconds = max(1.0, float(max_seconds))
        self.refine = bool(refine)
        self.guard = guard

    async def _query(
        self,
        instruction: str,
        frame: Frame,
        *,
        should_stop: Callable[[], bool],
        refined: bool = False,
    ) -> tuple[str, float, float]:
        msgs = _grounding_messages(instruction, frame, self.space, refined=refined)
        t0 = time.perf_counter()
        chunks: list[str] = []
        stream = self.provider.stream(msgs, images=[frame], max_tokens=200)
        try:
            async for delta in stream:
                if should_stop():
                    break
                chunks.append(str(delta))
        finally:
            aclose = getattr(stream, "aclose", None)
            if callable(aclose):
                try:
                    await aclose()
                except Exception:
                    pass
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        timing = getattr(self.provider, "timing", None)
        inf_ms = float(getattr(timing, "inference_ms", None) or elapsed_ms)
        return "".join(chunks), elapsed_ms, inf_ms

    async def point(
        self,
        instruction: str,
        *,
        frames,
        dispatch: Callable[[str], Awaitable[bool]],
        should_stop: Callable[[], bool] = lambda: False,
        stop_after_press: bool = False,
    ) -> PointResult:
        t_start = time.perf_counter()
        res = PointResult(status="done")
        if should_stop():
            res.status = "stopped"
            return res

        frame = frames.newest() if hasattr(frames, "newest") else None
        if frame is None and hasattr(frames, "wait_first"):
            try:
                frame = await frames.wait_first(timeout=min(2.0, self.max_seconds))
            except Exception:
                frame = None
        if frame is None:
            res.status = "error"
            res.detail = "no frame available for grounding"
            return res

        if self.guard is not None:
            try:
                self.guard(frame.jpeg)
            except Exception as exc:
                res.status = "error"
                res.detail = f"frame guard rejected frame: {exc}"
                return res

        res.setup_ms = (time.perf_counter() - t_start) * 1000.0
        try:
            async with asyncio.timeout(self.max_seconds):
                raw, step_ms, inf_ms = await self._query(instruction, frame, should_stop=should_stop, refined=False)
                if should_stop():
                    res.status = "stopped"
                    return res
                res.steps += 1
                res.step_ms.append(step_ms)
                res.inference_ms.append(inf_ms)

                action = parse_grounding_reply(
                    raw,
                    frame.width,
                    frame.height,
                    space=self.space,
                    instruction=instruction,
                )
                if action is None:
                    res.status = "impossible"
                    res.detail = "grounding model returned no valid coordinates"
                    return res
                if not action.found:
                    res.status = "impossible"
                    res.detail = action.reason or "target not visible"
                    return res

                # Optional coarse-to-fine local crop refinement for small targets on high-res displays.
                if (
                    self.refine
                    and action.verb in ("click", "double", "right", "middle", "move")
                    and max(frame.width, frame.height) >= REFINE_MIN_EDGE
                    and not should_stop()
                ):
                    cropped = crop_around(frame, action.x, action.y)
                    if cropped is not None:
                        crop_frame, ox, oy = cropped
                        try:
                            raw2, step_ms2, inf_ms2 = await self._query(
                                instruction, crop_frame, should_stop=should_stop, refined=True
                            )
                            if should_stop():
                                res.status = "stopped"
                                return res
                            res.steps += 1
                            res.step_ms.append(step_ms2)
                            res.inference_ms.append(inf_ms2)
                            refined_act = parse_grounding_reply(
                                raw2,
                                crop_frame.width,
                                crop_frame.height,
                                space=self.space,
                                instruction=instruction,
                            )
                            if refined_act is not None and refined_act.found:
                                action = GroundedAction(
                                    found=True,
                                    verb=action.verb,
                                    x=max(0, min(frame.width - 1, ox + refined_act.x)),
                                    y=max(0, min(frame.height - 1, oy + refined_act.y)),
                                    dx=action.dx,
                                    dy=action.dy,
                                )
                        except (ProviderError, TimeoutError):
                            # Refinement failure is non-fatal: keep the validated coarse coordinates.
                            pass

                line = action.to_command_line()
                res.lines.append(line)
                if action.verb in ("click", "double", "right", "middle", "drag", "scroll"):
                    res.first_press_ms = (time.perf_counter() - t_start) * 1000.0
                if should_stop():
                    res.status = "stopped"
                    return res
                ok = await dispatch(line)
                if not ok:
                    res.status = "stopped" if should_stop() else "error"
                    if res.status == "error":
                        res.detail = f"dispatched line rejected: {line}"
                    return res
                if stop_after_press and res.first_press_ms is not None:
                    res.status = "pressed"
                else:
                    res.status = "done"
                return res
        except TimeoutError:
            res.status = "timeout"
            res.detail = f"grounding exceeded {self.max_seconds:.1f} s"
            return res
        except ProviderError as exc:
            res.status = "error"
            res.detail = str(exc)
            return res
