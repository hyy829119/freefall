"""Resolve a spoken target ("the search field", "the second result") to a point.

Order, cheapest first:
1. the accessibility tree from the client (zero model cost, a few ms);
2. a grounding model on the newest frame (configurable: Gemini computer use,
   any vision model through a provider spec, or a local MLX/LM Studio server
   through `openai-compatible:` / `lmstudio:`).

The live model never sends raw coordinates it is unsure of: it names the
target and this module finds it.
"""

from __future__ import annotations

import asyncio
import re
import time
from dataclasses import dataclass
from typing import Any, Awaitable, Callable

from ..elements import ElementStore, ElementTable
from ..providers.base import Message
from ..types import Frame

TEXT_ROLES = {"AXTextField", "AXTextArea", "AXSearchField", "AXComboBox", "field", "textarea", "combobox"}
BUTTON_ROLES = {
    "AXButton",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXCheckBox",
    "AXRadioButton",
    "AXTab",
    "AXMenuItem",
    "button",
    "link",
    "checkbox",
    "radio",
    "tab",
    "menuitem",
}
ROLE_WORDS: dict[str, set[str]] = {
    "field": TEXT_ROLES,
    "box": TEXT_ROLES,
    "input": TEXT_ROLES,
    "textbox": TEXT_ROLES,
    "searchbox": TEXT_ROLES,
    "bar": TEXT_ROLES,
    "button": BUTTON_ROLES,
    "link": {"AXLink", "link"},
    "checkbox": {"AXCheckBox", "checkbox"},
    "tab": {"AXTab", "AXRadioButton", "tab", "radio"},
    "menu": {"AXMenuItem", "AXMenuButton", "AXPopUpButton", "AXMenuBarItem", "menuitem"},
}
ORDINALS = {
    "first": 1,
    "1st": 1,
    "second": 2,
    "2nd": 2,
    "third": 3,
    "3rd": 3,
    "fourth": 4,
    "4th": 4,
    "fifth": 5,
    "5th": 5,
    "sixth": 6,
    "6th": 6,
    "seventh": 7,
    "eighth": 8,
    "ninth": 9,
    "tenth": 10,
    "last": -1,
}
STOP = {
    "the",
    "a",
    "an",
    "on",
    "in",
    "of",
    "to",
    "at",
    "for",
    "please",
    "that",
    "this",
    "it",
    "one",
    "item",
    "element",
    "named",
    "called",
    "labeled",
    "with",
    "list",
    "page",
    "screen",
    "window",
    "click",
    "open",
    "press",
    "tap",
}
SPATIAL_HINTS = {
    "left",
    "right",
    "top",
    "bottom",
    "upper",
    "lower",
    "sidebar",
    "header",
    "footer",
    "toolbar",
}
INTERACTIVE = (
    TEXT_ROLES
    | BUTTON_ROLES
    | {
        "AXCell",
        "AXRow",
        "AXMenuBarItem",
        "AXDisclosureTriangle",
        "AXImage",
        "AXStaticText",
        "cell",
        "row",
        "slider",
        "image",
        "text",
    }
)


def words(text: str) -> list[str]:
    out = []
    for w in re.findall(r"[a-z0-9]+", text.lower()):
        out.append(w[:-1] if len(w) > 3 and w.endswith("s") and not w.endswith("ss") else w)
    return out


@dataclass
class Found:
    x: int
    y: int
    label: str
    via: str  # "ax" | "grounder:<name>"
    ms: float
    score: float = 1.0
    role: str = ""

    def as_dict(self) -> dict[str, Any]:
        return {"x": self.x, "y": self.y, "label": self.label, "via": self.via, "ms": round(self.ms, 1)}


@dataclass(frozen=True)
class Ambiguous:
    """Several controls fit the words equally well: the user has to say which."""

    target: str
    labels: tuple[str, ...] = ()

    @property
    def message(self) -> str:
        which = f": {', '.join(self.labels)}" if self.labels else ""
        return f"more than one control fits {self.target!r}{which}. Ask the user which one, never guess"


def candidate_name_text(c: dict) -> str:
    return " ".join(str(c.get(k) or "") for k in ("title", "label", "placeholder", "id"))


def candidate_text(c: dict) -> str:
    return " ".join(str(c.get(k) or "") for k in ("title", "label", "placeholder", "id", "value"))


def describe(c: dict) -> str:
    name = next((c[k] for k in ("title", "label", "placeholder", "id") if c.get(k)), "")
    return f"{c.get('role', '')} '{name}'".strip()


def _word_hit(w: str, name_words: set[str], value_words: set[str]) -> float:
    """Score one target word against a candidate's name vs value words.

    Exact word matches beat forward prefixes (`x.startswith(w)`), and matches
    in the control's own name (`title`/`label`/`placeholder`/`id`) beat matches
    that appear only inside `value` (such as a browser URL bar containing the
    page's title). Reverse prefixes (`w.startswith(x)`) are intentionally
    disallowed so `"mouse"` cannot tie `"Mousepads"`.
    """
    if w in name_words:
        return 1.0
    if len(w) >= 3 and any(x.startswith(w) for x in name_words):
        return 0.85
    if w in value_words:
        return 0.75
    if len(w) >= 3 and any(x.startswith(w) for x in value_words):
        return 0.6
    return 0.0


def score_candidate(target_words: list[str], roles: set[str] | None, c: dict) -> float:
    name_words = set(words(candidate_name_text(c)))
    value_words = set(words(str(c.get("value") or "")))
    if not target_words:
        s = 0.6 if roles else 0.0
    else:
        hit = sum(_word_hit(w, name_words, value_words) for w in target_words)
        s = hit / len(target_words)
    role = c.get("role", "")
    if roles:
        s = s + 0.3 if role in roles else s * 0.5
    if role == "AXStaticText":
        s *= 0.8
    elif role not in INTERACTIVE:
        s *= 0.6
    if c.get("w", 1) <= 0 or c.get("h", 1) <= 0:
        s = 0.0
    return min(s, 1.0)


def _name_tightness(target_words: list[str], c: dict) -> float:
    """Prefer controls whose own name closely matches the target words."""
    if not target_words:
        return 0.0
    name_words = set(words(candidate_name_text(c)))
    if not name_words:
        return 0.0
    exact = sum(1 for w in target_words if w in name_words)
    return exact / max(len(name_words), len(target_words))


def _named_hints(hints: set[str], c: dict) -> set[str]:
    """The direction words that are part of this control's own name."""
    return hints & set(words(candidate_name_text(c))) if hints else set()


def _name_phrase(toks: list[str], c: dict) -> bool:
    """The control's title or label is said word for word in the target."""
    for k in ("title", "label"):
        name = words(str(c.get(k) or ""))
        if name and any(toks[i : i + len(name)] == name for i in range(len(toks))):
            return True
    return False


def _said_position(hints: set[str], c: dict) -> tuple[float | None, float | None]:
    """The parts of the control's position the target names, else None."""
    across = hints & {"left", "right", "sidebar"}
    down = hints & {"top", "upper", "header", "toolbar", "bottom", "lower", "footer"}
    return (float(c.get("x", 0)) if across else None, float(c.get("y", 0)) if down else None)


def _spatial_rank(hints: set[str], c: dict) -> tuple[float, float]:
    """Higher tuple wins when scores tie. Defaults to higher on screen (-y)."""
    x = float(c.get("x", 0))
    y = float(c.get("y", 0))
    primary = 0.0
    if "right" in hints:
        primary += x
    elif "left" in hints or "sidebar" in hints:  # a sidebar is on the left unless the target says right
        primary -= x
    if "bottom" in hints or "lower" in hints or "footer" in hints:
        secondary = y
    else:
        secondary = -y
    return (primary, secondary)


def _usable(c: dict) -> bool:
    """A row the matcher can place: a role, and a box in whole or part pixels."""
    return isinstance(c.get("role"), str) and all(type(c.get(k)) in (int, float) for k in ("x", "y", "w", "h"))


def _same_place(a: dict, b: dict) -> bool:
    """One control listed twice (a button and the text inside it)."""

    def holds(o: dict, i: dict) -> bool:
        x, y = i["x"] + i["w"] / 2, i["y"] + i["h"] / 2
        return o["x"] <= x <= o["x"] + o["w"] and o["y"] <= y <= o["y"] + o["h"]

    return holds(a, b) and holds(b, a)


def match_or_ask(target: str, candidates: list[dict]) -> tuple[dict, float] | Ambiguous | None:
    """`match_ax`, but Ambiguous where it could only guess: controls that tie
    on everything the user said, or a position counted past a row whose place
    is unknown."""
    usable = [c for c in candidates if _usable(c)]
    if len(usable) < len(candidates) and any(t in ORDINALS for t in words(target)):
        return Ambiguous(target)
    ties: list[dict] = []
    m = match_ax(target, usable, ties=ties)
    if m is None:
        return None
    others = [c for c in ties if c is not m[0] and not _same_place(c, m[0])]
    if not others:
        return m
    shown = sorted([m[0], *others], key=lambda c: (c["y"], c["x"]))[:5]
    return Ambiguous(target, tuple(f"{describe(c)} at {int(c['x'])},{int(c['y'])}" for c in shown))


def match_ax(
    target: str, candidates: list[dict], threshold: float = 0.5, *, ties: list[dict] | None = None
) -> tuple[dict, float] | None:
    """Best AX candidate for a description, with ordinals ("second result").
    `ties` collects every candidate the target's words cannot tell from it."""
    toks = words(target)
    ordinal = next((ORDINALS[t] for t in toks if t in ORDINALS), None)
    roles: set[str] | None = None
    for t in toks:
        if t in ROLE_WORDS:
            roles = (roles or set()) | ROLE_WORDS[t]
    raw_content = [t for t in toks if t not in STOP and t not in ORDINALS and t not in ROLE_WORDS]
    hints = {t for t in raw_content if t in SPATIAL_HINTS}
    core_content = [t for t in raw_content if t not in SPATIAL_HINTS]
    # Use spatial words as positioning hints only when other content words exist
    # (so literal labels like "(Top)" keep "top" as the content word).
    content = core_content if core_content else raw_content
    if not core_content:
        hints = set()

    def _score_all(cw: list[str]) -> list[tuple[float, dict]]:
        out = [(score_candidate(cw, roles, c), c) for c in candidates]
        return [(s, c) for s, c in out if s > 0]

    scored = _score_all(content)
    # If spatial words were actually part of a control's literal title and
    # stripping them found nothing above threshold, fall back to raw_content.
    if hints and (not scored or max(s for s, _ in scored) < threshold):
        scored = _score_all(raw_content)
        content = raw_content
        hints = set()
    if not scored:
        return None
    best = max(s for s, _ in scored)
    if best < threshold:
        return None
    if ordinal is None:
        # Equal matches: open menu/popover/sheet/dialog wins, then tighter
        # control-name match, then position (or higher on screen). A direction
        # word in a control's own name counts as its name ("Move Left" next to
        # "Move Right"); as a position only for controls not named with it.
        def rank(sc):
            s, c = sc
            named = _named_hints(hints, c)
            return (
                round(s, 4),
                bool(c.get("layer")),
                round(_name_tightness(content + sorted(named), c), 4),
                len(named),
                bool(named) and _name_phrase(toks, c),
                _spatial_rank(hints - named, c),
            )

        s, c = max(scored, key=rank)
        if ties is not None:
            said = _said_position(hints, c)
            ties += [
                o for t, o in scored if rank((t, o))[:-1] == rank((s, c))[:-1] and _said_position(hints, o) == said
            ]
        return c, s
    # Ordinals: among good matches, keep the most common role (rows of
    # results rather than the heading that also says "results"), then count
    # in reading order.
    group = [(s, c) for s, c in scored if s >= best - 0.15]
    # "second Save" counts the buttons named Save, not "Save As" between them.
    exact = [(s, c) for s, c in group if any(words(str(c.get(k) or "")) == content for k in ("title", "label"))]
    if len(exact) > 1:
        group = exact
    if any(_named_hints(hints, c) and _name_phrase(toks, c) for _, c in group):
        group = [(s, c) for s, c in group if _name_phrase(toks, c)]  # "second Move Right" skips "Move Left"
    counts: dict[str, int] = {}
    for _, c in group:
        counts[c.get("role", "")] = counts.get(c.get("role", ""), 0) + 1
    role = max(counts, key=lambda r: (counts[r], r in INTERACTIVE and r != "AXStaticText"))
    group = sorted(
        (c for _, c in group if c.get("role", "") == role), key=lambda c: (round(c.get("y", 0) / 8), c.get("x", 0))
    )
    if not group:
        return None
    i = len(group) - 1 if ordinal == -1 else ordinal - 1
    if i >= len(group):
        return None
    return group[i], best


class ProviderGrounder:
    """Ask a vision model for one `click X Y` line on the newest frame.

    Works with `gemini-computer-use:<model>` (native computer-use actions on
    a 0-999 grid, mapped back to frame pixels by the adapter), any provider
    that takes images, and local servers (MLX via `mlx_vlm.server` or LM
    Studio) through `openai-compatible:` / `lmstudio:` specs.
    """

    def __init__(self, spec: str, config):
        from ..providers import get_provider

        self.spec = spec
        self.provider = get_provider(spec, config)
        self.name = spec
        self.calls = 0
        self.input_tokens = 0
        self.output_tokens = 0

    async def locate(self, target: str, frame: Frame) -> tuple[int, int] | None:
        from ..commands import GRID, NORM1000
        from ..point.grounding import parse_grounding_point, resolve_grounding_space

        space = resolve_grounding_space(self.provider, getattr(self, "spec", ""))
        grid = space == NORM1000  # e.g. Gemini, UI-TARS, Holo3, Qwen3-VL point on a 0-1000 grid
        units = (
            f"on a 0-{GRID} grid (0 0 top-left, {GRID} {GRID} bottom-right)"
            if grid
            else f"in screenshot pixels (the screenshot is {frame.width}x{frame.height})"
        )
        prompt = (
            f"Click the center of: {target}.\n"
            f'Reply with exactly one line `click X Y` {units}, or `say "not found"` if it is not visible.'
        )
        msgs = [
            Message("system", "You are a GUI grounding model. Output one command line only."),
            Message("user", prompt),
        ]
        text = ""
        self.calls += 1
        async for chunk in self.provider.stream(msgs, images=[frame], max_tokens=200):
            text += chunk
        t = getattr(self.provider, "timing", None)
        self.input_tokens += getattr(t, "input_tokens", 0) or 0
        self.output_tokens += getattr(t, "output_tokens", 0) or 0
        return parse_grounding_point(text, frame.width, frame.height, space=space, instruction=target)


AxQuery = Callable[[], Awaitable[list[dict] | None]]
AX_POLL_S = 0.25


class Resolver:
    """Tiers: AX fuzzy match (free, ms) -> a choice question over the numbered
    AX table (Decisions API, text only) -> pixel grounder on the frame."""

    def __init__(
        self,
        ax_query: AxQuery | None,
        grounder: ProviderGrounder | None,
        frame: Callable[[], Frame | None],
        chooser=None,
        max_choices: int = 40,
        *,
        elements: ElementStore | None = None,
    ):
        self.ax_query = ax_query
        self.elements = elements
        self.grounder = grounder
        self.frame = frame
        self.chooser = chooser  # a Decider; None disables the choice tier
        self.max_choices = max_choices
        self.stats = {"ax": 0, "ax_choice": 0, "grounder": 0, "miss": 0, "ambiguous": 0}

    def _found(self, c: dict, via: str, t0: float, score: float) -> Found:
        return Found(
            int(c["x"] + c["w"] / 2),
            int(c["y"] + c["h"] / 2),
            describe(c),
            via,
            (time.perf_counter() - t0) * 1000,
            score,
            c.get("role", ""),
        )

    async def _choose(self, target: str, cands: list[dict]) -> dict | None:
        from ..decide.base import Question

        usable = [c for c in cands if _usable(c) and c["w"] > 0 and c["h"] > 0][: self.max_choices]
        if not usable:
            return None
        # Reading order, numbered, so "second" and "below X" are answerable.
        usable.sort(key=lambda c: (round(c.get("y", 0) / 8), c.get("x", 0)))
        options = [
            f"{i + 1}. {describe(c)}" + (f" = {c['value'][:40]!r}" if c.get("value") else "")
            for i, c in enumerate(usable)
        ]
        options.append("none of these")
        q = Question(
            name="target",
            kind="choice",
            instructions=f"Elements of the app on screen, in reading order (top to bottom). Which one does the user mean by: {target!r}?",
            options=options,
        )
        try:
            async with asyncio.timeout(6):
                answers = await self.chooser.decide([q])
        except Exception:
            return None
        a = answers[0] if answers else None
        if a is None or not a.choice or a.choice == "none of these":
            return None
        p = (a.probabilities or {}).get(a.choice, a.confidence if a.confidence is not None else 1.0)
        if p is not None and p < 0.4:
            return None
        return usable[options.index(a.choice)] if a.choice in options else None

    async def _wait_for_retry(self, target: str, previous: ElementTable | None, delay: float) -> None:
        """A matching push wakes a fresh AX query; never act on the pushed coordinates."""
        if self.elements is None:
            await asyncio.sleep(delay)
            return
        try:
            async with asyncio.timeout(delay):
                while True:
                    previous = await self.elements.next_table(previous)
                    if match_ax(target, list(previous.elements.values())):
                        return
        except TimeoutError:
            pass  # The table can be truncated or the client may not push one.

    async def find(self, target: str, *, wait_s: float = 1.5) -> Found | Ambiguous | None:
        """AX first (retrying briefly: the element may be about to appear),
        then the grounder. Ambiguous when only the user can say which."""
        t0 = time.perf_counter()
        deadline = t0 + wait_s
        cands: list[dict] | None = None
        while self.ax_query is not None:
            # A table can arrive while the client is answering ax.query.
            previous = self.elements.latest if self.elements is not None else None
            cands = await self.ax_query()
            if cands is None:  # client cannot answer AX queries
                break
            m = match_or_ask(target, cands)
            if isinstance(m, Ambiguous):
                self.stats["ambiguous"] += 1
                return m
            if m:
                c, s = m
                self.stats["ax"] += 1
                return self._found(c, "ax", t0, s)
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                break
            await self._wait_for_retry(target, previous, min(AX_POLL_S, remaining))
        if cands and self.chooser is not None:
            c = await self._choose(target, cands)
            if c is not None:
                self.stats["ax_choice"] += 1
                return self._found(c, "ax+choice", t0, 0.8)
        frame = self.frame()
        if self.grounder is not None and frame is not None:
            try:
                async with asyncio.timeout(15):
                    pt = await self.grounder.locate(target, frame)
            except Exception:
                pt = None
            if pt:
                self.stats["grounder"] += 1
                return Found(
                    pt[0], pt[1], target, f"grounder:{self.grounder.name}", (time.perf_counter() - t0) * 1000, 0.7
                )
        self.stats["miss"] += 1
        return None
