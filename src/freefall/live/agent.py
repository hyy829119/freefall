"""The always-on live session: one realtime model hears the user and watches
the screen; its function calls become Freefall line commands.

    mic PCM ──────────────┐
    screen frames (≤fps) ─┼─> LiveBackend (Gemini Live / OpenAI Realtime / Qwen)
                          │         │ tool calls          │ transcripts, audio
                          │         v                     v
                          │   act / find / check / say / task   -> client bubble, speaker
                          │     │      │      │            └─ delegate -> planner loop
                          │     │      │      └─ Decider (Decisions API)
                          │     │      └─ Resolver: AX tree -> grounding model
                          │     └─ Session.live_act -> safety gate -> computer.commands
"""

from __future__ import annotations

import asyncio
import json
import re
import time
from dataclasses import dataclass, field
from io import BytesIO
from typing import Any

from PIL import Image, ImageChops

from .. import draw
from ..commands import POINTER, VERB_ALIASES, Command, Rejected, parse_line, quote
from ..decide.base import Question
from ..platforms import resolve_platform
from ..redact import redact
from ..types import Frame, ToolSpec
from .base import LiveBackend, LiveEvent, Usage
from .resolve import Ambiguous, Found, Resolver


_DEFAULT_TURN = "Act with tools as soon as the request is clear, even mid-sentence; harmless steps need no permission. Keep spoken replies to a few words and never read out coordinates."
_SPOKEN_TURN = (
    "Wait for a clear request directed to you. Ignore background chatter, your own voice and screen changes alone. "
    "Let the user finish before acting. Respond once in a short, complete sentence unless asked for detail. "
    "Finish any tools before speaking. Never narrate routine steps or read out coordinates. After answering, stay silent."
)


_EXAMPLE_PATH = r"C:\new\test.txt"


def live_prompt(platform: str | None = None) -> str:
    """Build the live session prompt for the client's OS."""
    plat = resolve_platform(platform)
    device = {"windows": "Windows PC", "linux": "Linux computer"}.get(plat, "Mac")
    modifier = "cmd" if plat == "macos" else "ctrl"
    return rf"""You are Freefall, a voice and screen assistant on the user's {device}. You hear the user live and see their screen as a video (about one frame per second; the newest frame is the current screen).

{_DEFAULT_TURN}

Tools:
- act(lines): run Freefall command lines in order, one per item:
    click @"target"    double @"target"    move @"target"    scroll @"target" 0 5
    type "text"        press enter         press {modifier}+a       wait 300
  In type "text", write \\ for a literal backslash (e.g. type "C:\\temp\\notes.txt") so \n and \t stay text instead of Return or Tab.
  @"target" is a short description of a visible element ("search field", "Search button", "second result"); Freefall locates it. A ref from find (@t1) also works. Never write pixel coordinates.
  In a quoted type command, use \\ for a literal backslash, \n for a newline and \t for a tab.
  To type {_EXAMPLE_PATH}, pass these JSON arguments to act:
    {json.dumps({"lines": ["type " + quote(_EXAMPLE_PATH)]})}
  To fill a field: click @"the field", then type "text", then press enter if it should submit.
- find(target): check whether an element exists and where; returns a ref like t1.
- check(question): yes/no question about the current screen, answered by a fast verifier. Use it to confirm an outcome instead of guessing.
- say(text): show a short message on screen (for things the user must read).
- draw(lines): draw on the user's screen to show where, never acting, one line per item:
    circle @"target" 30    step 1 @"target" "Type here"    label @"target" "This one"    arrow 40 40 @"target"
    answer "a written answer with details"    clear
  @"target" becomes the target's centre. Drawings fade after a few seconds; Esc clears them.
- task(op, text): op "delegate" hands long or multi-app jobs to the planner (it works while you keep talking; you get a note when it ends), "add" notes a task for later, "status" lists tasks, "stop" stops the delegated job.

If a tool fails, fix it or tell the user in a few words. If the user corrects you, follow the correction. Spelled letters ("J E V") mean that exact word."""


LIVE_PROMPT = live_prompt()
ACT_LINE_LIMIT = 12

_WIKI_FILLER = {
    "go",
    "to",
    "on",
    "the",
    "die",
    "der",
    "das",
    "ein",
    "eine",
    "einen",
    "zur",
    "zu",
    "auf",
    "aufmachen",
    "oeffne",
    "öffne",
    "geh",
    "gehe",
    "open",
    "please",
}


def wikipedia_url_hint(text: str) -> str:
    """A direct article URL for a spoken Wikipedia request, or "" if none.

    The planner used to open the Wikipedia home page and report done, because
    it navigated by clicks. Handing it the exact article URL lets it open the
    page the user named in one step.
    """
    if "http" in text.lower() or "wikipedia" not in text.lower():
        return ""
    clean = text.split("\n")[0].strip().rstrip(".!?")
    words = clean.replace("-", " ").replace("–", " ").split()
    idx = next((i for i, w in enumerate(words) if w.lower().strip(".,!?") == "wikipedia"), -1)
    if idx < 0:
        return ""
    after = [w.strip(".,!?") for w in words[idx + 1 :]]
    while after and after[0].lower() in {"seite", "page", "von", "of", "zu", "about"}:
        after = after[1:]
    # "... von One Piece im Safari-Browser": the article ends where the
    # words about the browser or the place begin.
    for i, w in enumerate(after):
        if w.lower() in {"im", "in", "auf", "mit", "bei", "on", "with", "using", "bitte", "please"}:
            after = after[:i]
            break
    # Speech can put the verb last ("... von One Piece. gehe").
    while after and after[-1].lower() in _WIKI_FILLER:
        after = after[:-1]
    article_words = after
    if not article_words:
        before = [w.strip(".,!?") for w in words[:idx]]
        while before and before[0].lower() in _WIKI_FILLER:
            before = before[1:]
        article_words = before[-4:] if before else []
    article = " ".join(article_words).strip()
    if not article or article.lower() in {"seite", "page", "wikipedia"} or len(article) > 80:
        return ""
    lang = "en" if "page" in [w.lower() for w in words] else "de"
    from urllib.parse import quote as url_quote

    slug = "_".join(article.split())
    return f"https://{lang}.wikipedia.org/wiki/{url_quote(slug, safe='_-')}"


def full_delegate_text(delegated: str, heard: str) -> str:
    """The user's full utterance when the delegation is only a fragment of it.

    The voice model sometimes delegates a clipped tail of what was said
    ("…ikipedia-Seite.") while the final transcript on the agent holds the
    whole sentence. The planner can only do what it receives, so prefer the
    heard words whenever the delegation sits inside them.
    """
    text = " ".join(str(delegated or "").split())
    heard = " ".join(str(heard or "").split())
    if not text:
        return heard
    # Only a clipped delegation ("ikipedia-Seite.") is replaced. A clean
    # request the voice model wrote itself stays as it is: the transcript can
    # hold several things the user said, and gluing them together gave the
    # planner requests like "how are you ... open the page".
    if not heard or not text[0].islower():
        return text
    low_text = text.lower()
    parts = [p.strip() for p in re.split(r"(?<=[.!?])\s+", heard) if p.strip()]
    for part in reversed(parts):
        low_part = part.lower()
        for drop in range(0, 4):
            core = low_text[drop:].rstrip(".!?")
            if core and core in low_part and len(part) > len(text):
                return part
    return text


TOOLS = [
    ToolSpec(
        "act",
        'Run Freefall command lines in order (click @"target", type "text", press KEY, scroll, wait). Use @"description" or a find ref instead of coordinates.',
        {
            "type": "object",
            "properties": {
                "lines": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": f"One command per item, at most {ACT_LINE_LIMIT} per call.",
                }
            },
            "required": ["lines"],
        },
    ),
    ToolSpec(
        "find",
        "Locate a visible UI element by description. Returns a ref (t1, t2...) for act, or found=false.",
        {"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]},
    ),
    ToolSpec(
        "check",
        "Ask a fast verifier a yes/no question about the current screen, e.g. 'Does the result list show Jev?'.",
        {"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]},
    ),
    ToolSpec(
        "say",
        "Show a short message to the user on screen.",
        {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    ),
    ToolSpec(
        "draw",
        'Draw on the user\'s screen to show where (circle, arrow, step badge, label, answer card, clear). Never acts. Use @"description" for a place.',
        {
            "type": "object",
            "properties": {
                "lines": {"type": "array", "items": {"type": "string"}, "description": "One draw line per item."}
            },
            "required": ["lines"],
        },
    ),
    ToolSpec(
        "task",
        "Task list and delegation. op: delegate (planner runs a long job in the background), add, status, stop.",
        {
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["delegate", "add", "status", "stop"]},
                "text": {"type": "string"},
            },
            "required": ["op"],
        },
    ),
]

_VERB = re.compile(r"^\s*(?:[-*•>]+\s*|\d+[.)]\s+|`+)?([A-Za-z_]+)\b")
REF = re.compile(r'(?:(?<=^)|(?<=[\s(,]))@(?:"([^"]+)"|\'([^\']+)\'|(t\d+)\b)')
# Lines whose @"target" / @tN become coordinates: pointer actions, and
# Guide's `point` (it shows a place, never acts), whose target is only the
# word right after it: `point "instruction"` is text and stays verbatim.
REF_VERBS = POINTER | {"point"}
RAW_TOLERANCE_PX = 16


@dataclass
class LiveMetrics:
    started_t: float = 0.0
    frames_sent: int = 0
    frames_skipped: int = 0
    crops_sent: int = 0
    audio_s: float = 0.0
    tool_calls: list[dict] = field(default_factory=list)
    usage: Usage = field(default_factory=Usage)
    decisions: int = 0
    decision_tokens: int = 0
    interrupts: int = 0
    errors: list[str] = field(default_factory=list)
    speech_events: list[tuple[float, bool]] = field(default_factory=list)


def voiced(pcm: bytes, threshold: float = 0.01) -> bool:
    """Cheap energy check on PCM16LE (RMS over full scale)."""
    import array
    import math

    a = array.array("h")
    a.frombytes(pcm[: len(pcm) // 2 * 2][:4800])  # first 100 ms is plenty
    if not a:
        return False
    return math.sqrt(sum(x * x for x in a[::4]) / len(a[::4])) / 32768 > threshold


def _thumbnail(img: Image.Image) -> Image.Image:
    return img.convert("L").resize((160, max(1, round(img.height * 160 / img.width))))


def diff_box(
    prev: Image.Image | None, cur: Image.Image, threshold: int = 24
) -> tuple[float, tuple[int, int, int, int] | None]:
    """(changed fraction 0..1, bounding box in `cur` pixels) between frames."""
    if prev is None or prev.size != cur.size:
        return 1.0, (0, 0, cur.width, cur.height)
    return _diff_thumbs(_thumbnail(prev), _thumbnail(cur), cur.size, threshold)


def _diff_thumbs(a: Image.Image, b: Image.Image, size: tuple[int, int], threshold: int = 24):
    w, h = b.size
    d = ImageChops.difference(a, b).point(lambda v: 255 if v > threshold else 0)
    box = d.getbbox()
    if box is None:
        return 0.0, None
    sx, sy = size[0] / w, size[1] / h
    full = (int(box[0] * sx), int(box[1] * sy), int(box[2] * sx) + 1, int(box[3] * sy) + 1)
    frac = (box[2] - box[0]) * (box[3] - box[1]) / (w * h)
    return frac, full


@dataclass
class _SentScreen:
    jpeg: bytes
    view: tuple
    thumb: Image.Image


QUEUED_AFTER_DENY = "skipped: an earlier action was denied, so this one did not run"

# Outcome words that mean the line did not run. They also appear inside text
# the user asked to type, so only the outcome is inspected, never the command.
_ACT_FAIL = ("denied", "error", "skipped", "busy", "refused")


def _escaped(text: str, i: int) -> bool:
    """Whether the quote at text[i] is escaped: an odd run of backslashes
    before it. quote() writes a name ending in a backslash as two backslashes
    and then the closing quote, which is not escaped."""
    n = 0
    while i - n - 1 >= 0 and text[i - n - 1] == "\\":
        n += 1
    return n % 2 == 1


def _trailing_group(text: str) -> str | None:
    """The text inside the last balanced parenthesis group at the end of
    `text`, or None. Parentheses inside double-quoted text (element names,
    typed text; inner quotes are backslash-escaped) do not count."""
    if not text.endswith(")"):
        return None
    depth, quoted = 0, False
    for i in range(len(text) - 1, -1, -1):
        c = text[i]
        if c == '"' and not _escaped(text, i):
            quoted = not quoted
        elif quoted:
            continue
        elif c == ")":
            depth += 1
        elif c == "(":
            depth -= 1
            if depth == 0:
                return text[i + 1 : -1]
    return None


def act_denied(status: str) -> bool:
    """True when one `act` or `draw` result says the safety gate or the user
    denied that line: a bare `denied: ...` or the brain's trailing
    `(denied: ...)` group."""
    text = (status or "").strip()
    if text.startswith("denied"):
        return True
    return (_trailing_group(text) or "").startswith("denied")


def act_failed(status: str) -> bool:
    """True when one `act` result says that line did not run.

    A result is either a bare outcome (`busy: ...`, `denied: ...`) or a command
    plus the outcome the brain appends (`type "busy" (ok)`,
    `click 1 2 (denied: risk 1.00 (not confirmed))`).
    """
    text = (status or "").strip()
    if not text or text == "no result":
        return True
    # Only the brain's own trailing group counts: a reason can quote an
    # element name such as button "Send (ok)", which must never read as ok.
    outcome = _trailing_group(text)
    if outcome is None or not outcome.startswith((*_ACT_FAIL, "ok", "pointer ")):
        # No outcome group the brain wrote (bare "busy: ...", or a status
        # that cannot be read): fail closed, so it never lets a batch go on.
        return not text.endswith("(ok)")
    if outcome.startswith("ok"):
        return False
    if outcome.startswith("pointer "):
        kind = outcome.split()[1].rstrip(",") if len(outcome.split()) > 1 else ""
        return kind not in {"done", "pressed"}
    return outcome.startswith(_ACT_FAIL)


# How long Live's close waits for its pumps to finish a send and stop. A
# backend whose send ignores the cancellation is left behind: holding the
# session's stop is worse (session.py waits the same brief time for Live tools).
PUMP_CLOSE_WAIT_S = 2.0


def _consume_result(task: asyncio.Task) -> None:
    """Retrieve a pump's result: its failure is already in metrics.errors, and
    an unretrieved task exception is noise in brain.log."""
    if not task.cancelled():
        task.exception()


class LiveAgent:
    def __init__(
        self,
        session,
        backend: LiveBackend,
        resolver: Resolver,
        decider,
        *,
        crop_below: float = 0.3,
        keepalive_s: float = 60.0,
        idle_gap_s: float = 3.0,
        busy_hold_s: float = 4.0,
        speak: bool = False,
        # No new screen frame for this long ends Live: a client keeps a frame
        # at least every `heartbeat_s` (2 s by default), so silence this long
        # means its capture stopped (see `_watch_screen`).
        stall_s: float = 30.0,
    ):
        self.s = session
        self.backend = backend
        self.resolver = resolver
        self.decider = decider
        self.crop_below = crop_below
        self.keepalive_s = keepalive_s
        self.stall_s = stall_s
        # Frame pacing (LiveKit-style): the backend's max fps while the user
        # speaks or the agent acts, one frame per `idle_gap_s` otherwise.
        self.idle_gap_s = idle_gap_s
        self.busy_hold_s = busy_hold_s
        # Spoken replies are opt-in: the model's voice goes to the client only
        # when it asked for it (live.start speak: true); transcripts always do.
        self.speak = speak
        self.last_voice_t = -1e9
        self.last_tool_t = -1e9
        self.trace: list[dict[str, Any]] = []
        self.metrics = LiveMetrics()
        self.refs: dict[str, Found] = {}
        self.tasks: set[asyncio.Task] = set()
        self._delegate: asyncio.Task | None = None
        self._tool_tasks: dict[str, asyncio.Task] = {}
        self._cancelled_calls: set[str] = set()
        # Answers to finished calls by id (the newest 64): a call the
        # server delivers again, after a reconnect, gets its answer again
        # and never runs a second time.
        self._answered: dict[str, dict] = {}
        self.repeated_calls = 0
        self.loops: list[asyncio.Task] = []
        self.audio_q: asyncio.Queue[bytes | None] = asyncio.Queue(maxsize=500)
        self.act_lock = asyncio.Lock()
        # Bumped when an act or draw line is denied. A call queued behind the
        # denied one (waiting on act_lock) sees it change and does not run.
        self.denials = 0
        self.last_act_t: float | None = None
        self.agent_text = ""
        self.user_text = ""
        self.closed = False

    # ---------------------------------------------------------------- lifecycle
    async def start(self) -> None:
        platform = getattr(self.s, "platform", None)
        prompt = live_prompt(platform if isinstance(platform, str) else None)
        if self.speak and self.backend.name.startswith("openai-realtime:"):
            prompt = prompt.replace(_DEFAULT_TURN, _SPOKEN_TURN)
        await self.backend.connect(prompt, TOOLS)
        self.metrics.started_t = self.s.clock.now()
        self.loops = [
            asyncio.create_task(self._events()),
            asyncio.create_task(self._frames()),
            asyncio.create_task(self._audio()),
            asyncio.create_task(self._watch_screen()),
        ]
        for task in self.loops:
            task.add_done_callback(self._pump_done)

    def _pump_done(self, task: asyncio.Task) -> None:
        """A pump that dies on an error must end Live, not leave it half-running
        (the session would stay "on" while nothing is heard or seen any more)."""
        if task.cancelled() or self.closed:
            return
        exc = task.exception()
        if exc is None:
            return
        self.metrics.errors.append(f"{type(exc).__name__}: {exc}"[:200])
        if self.s.live is self:
            asyncio.create_task(self.s.live_stop(disconnected=True))

    async def close(self) -> None:
        self.closed = True
        cancelled_tools = self.cancel_tools()
        # A provider disconnect initiates shutdown from the event loop task itself.
        others = [t for t in self.loops if t is not asyncio.current_task()]
        for t in others:
            t.cancel()
            t.add_done_callback(_consume_result)
        if self._delegate is not None:
            await self.s.cancel_delegate(self._delegate)
        wait_tasks = [*others, *cancelled_tools]
        if wait_tasks:
            # Bounded: a send or cancelled tool cleanup must unwind before live_stop returns
            # (so Session.acting is released) without ever hanging stop.
            await asyncio.wait(wait_tasks, timeout=PUMP_CLOSE_WAIT_S)
        # The provider's own close gets the same bounded wait as the pumps, and
        # for the same reason: it runs as its own task, and the stop waits on it
        # for PUMP_CLOSE_WAIT_S rather than waiting for its cancellation to
        # finish. `wait_for` would not bound a cleanup that swallows the
        # cancellation (a socket retrying, a library that will not let go): it
        # waits for that cancellation to complete, which is the hang itself.
        closing = asyncio.create_task(self.backend.close())
        try:
            done, _ = await asyncio.wait({closing}, timeout=PUMP_CLOSE_WAIT_S)
        except asyncio.CancelledError:
            # The stop's caller was cancelled while the provider was closing:
            # the close is not abandoned with its outcome unread.
            closing.add_done_callback(self._note_close_failure)
            raise
        if closing in done:
            closing.result()  # a provider close that failed still surfaces here
        else:
            closing.cancel()
            closing.add_done_callback(_consume_result)
            self.metrics.errors.append(f"close: the provider did not close in {PUMP_CLOSE_WAIT_S:g} s")

    def _note_close_failure(self, task: asyncio.Task) -> None:
        """A provider close left running by a cancelled stop: its failure is
        still this run's, so it goes where the other close failures go."""
        if task.cancelled():
            return
        exc = task.exception()
        if exc is not None:
            self.metrics.errors.append(f"close: the provider close failed ({exc!r})")

    def cancel_tools(self) -> list[asyncio.Task]:
        """Cancel the running tool calls and return them, so a caller can wait
        until they have let go of the session. The calling task is left
        alone: `task stop` is itself a tool and has to finish Session.stop
        and send its reply."""
        caller = asyncio.current_task()
        cancelled = [t for t in list(self.tasks) if t is not caller and not t.done()]
        for t in cancelled:
            t.cancel()
        return cancelled

    def feed_audio(self, pcm: bytes) -> None:
        """Client mic PCM16 24 kHz. Never blocks the receive loop."""
        # Discard while speaking even if the outgoing socket is backed up.
        accepts_mic = getattr(self.backend, "accepts_mic", None)
        if accepts_mic is not None and not accepts_mic():
            return
        try:
            self.audio_q.put_nowait(pcm)
        except asyncio.QueueFull:
            pass

    # ------------------------------------------------------------------- pumps
    async def _send_failed(self, what: str, exc: Exception) -> None:
        """End Live cleanly when an audio or screen pump send fails (#3180)."""
        self.metrics.errors.append(f"{what}: {type(exc).__name__}: {redact(str(exc))[:200]}")
        if self.s.live is not self:
            return
        reason = f"Live stopped: {what} could not be sent"
        try:
            await self.s.emit("live.state", on=False, provider=redact(self.backend.name), error=reason)
        finally:
            if self.s.live is self:
                await self.s.live_stop(notify=False)

    async def _audio(self) -> None:
        while not self.closed:
            pcm = await self.audio_q.get()
            if pcm is None:
                return
            self.metrics.audio_s += len(pcm) / 2 / 24000
            if voiced(pcm):
                self.last_voice_t = self.s.clock.now()
            try:
                await self.backend.send_audio(pcm, 24000)
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                await self._send_failed("audio", exc)
                return

    def frame_gap(self) -> float:
        """Seconds between frames right now (see __init__)."""
        now = self.s.clock.now()
        busy = now - self.last_voice_t < 1.0 or now - self.last_tool_t < self.busy_hold_s or bool(self.tasks)
        fast = 1.0 / max(0.05, self.backend.max_fps)
        return fast if busy else max(fast, self.idle_gap_s)

    def frame_held(self, frame: Frame) -> bool:
        """True while the client holds frames (e.g. password protection)."""
        hold = getattr(self.s, "frame_hold", None)
        if callable(hold) and type(hold).__module__ != "unittest.mock":
            return bool(hold(frame))
        held = getattr(self.s, "frames_held", None)
        if callable(held) and type(held).__module__ != "unittest.mock":
            return held() is not None
        return isinstance(held, tuple)

    async def _frames(self) -> None:
        """Change-gated frames at <= the backend's fps (paced by activity);
        crops of small changes for backends that bill each image separately."""
        ring = self.s.ring
        last_seq, last_sent, prev = 0, -1e9, None
        while not self.closed:
            f = await ring.wait_for(lambda f, after=last_seq: f.seq > after, timeout=5)
            if f is None and (prev is None or getattr(self.backend, "idle_s", 0.0) <= self.keepalive_s):
                continue
            # Wait out the gap, but wake early when the user starts talking.
            while (wait := self.frame_gap() - (time.monotonic() - last_sent)) > 0:
                await asyncio.sleep(min(wait, 0.1))
            f = ring.newest()
            if f is None:
                continue
            last_seq = f.seq
            # A headless Qwen session never gets audio. Avoid decoding every
            # frame when the provider already knows it cannot send it (#1254).
            can_send = getattr(self.backend, "can_send_screen", None)
            if self.frame_held(f) or (can_send is not None and not can_send(f)):
                self.metrics.frames_skipped += 1
                continue
            # A steady stream of identical captures can keep wait_for from ever
            # timing out even while the backend has received nothing for a minute.
            keepalive = prev is not None and getattr(self.backend, "idle_s", 0.0) > self.keepalive_s
            send_screen = getattr(self.backend, "send_screen", None)
            try:
                update = self._frame_update(f, prev, keepalive, with_image=send_screen is not None)
            except (OSError, ValueError, Image.DecompressionBombError):
                continue
            if update is None:
                self.metrics.frames_skipped += 1
                continue
            send, note, screen, img = update
            try:
                if send_screen is not None:
                    sent = await send_screen(f, img, self.frame_held)
                else:
                    sent = await self.backend.send_frame(send, note)
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                await self._send_failed("screen", exc)
                return
            if sent:
                self.metrics.frames_sent += 1
                if send_screen is None and send is not f:
                    self.metrics.crops_sent += 1
                last_sent = time.monotonic()
                prev = screen  # the full source of an accepted crop, never a rejected or gated frame
            elif send_screen is not None:
                self.metrics.frames_skipped += 1

    def _frame_update(
        self, f: Frame, prev: _SentScreen | None, keepalive: bool, *, with_image: bool = False
    ) -> tuple[Frame, str, _SentScreen, Image.Image | None] | None:
        # Sequence and capture times advance even for identical pixels. A new
        # display, coordinate space or connection needs a fresh full screen.
        view = (
            f.width,
            f.height,
            f.display,
            f.meta.get("display"),
            f.meta.get("region"),
            f.meta.get("scale"),
            getattr(self.backend, "reconnects", 0),
        )
        if prev is not None and prev.view != view:
            prev = None
        if prev is not None and f.jpeg == prev.jpeg:
            if not keepalive:
                return None
            if not with_image:
                return f, "", prev, None
            with Image.open(BytesIO(f.jpeg)) as im:
                return f, "", prev, im.convert("RGB")

        with Image.open(BytesIO(f.jpeg)) as im:
            img = im.convert("RGB") if with_image else (im if im.mode == "RGB" else im.convert("RGB"))
            screen = _SentScreen(f.jpeg, view, _thumbnail(img))
            if prev is not None and not keepalive:
                frac, box = _diff_thumbs(prev.thumb, screen.thumb, img.size)
                if box is None:
                    return None
                if not with_image and self.backend.prefers_crops and frac < self.crop_below:
                    crop, note = self._crop(f, img, box)
                    return crop, note, screen, None
            return f, "", screen, (img if with_image else None)

    async def _watch_screen(self) -> None:
        """End Live when the client stops sending new screen frames.

        A client keeps a frame at least every `heartbeat_s`, so a ring that
        gets no new frame for `stall_s` means its capture stopped: the display
        went away, the capture permission was taken back, or the client is
        wedged. Without this, the frame pump reads that as "nothing changed"
        for ever, and once nothing has been sent for `keepalive_s` it resends
        the last frame to keep the provider's idle timer away, so Live stays on
        with a screen it can no longer see.

        A hold is not a stall: the client keeps the newest frame on purpose,
        and the wait starts again when the hold clears.
        """
        newest = self.s.ring.newest()
        last_seq = newest.seq if newest is not None else 0
        fresh_t = self.s.clock.now()
        while not self.closed:
            await asyncio.sleep(max(0.05, min(1.0, self.stall_s / 2)))
            if getattr(self.s, "frames_held", None) is not None:
                fresh_t = self.s.clock.now()
                continue
            newest = self.s.ring.newest()
            if newest is not None and newest.seq > last_seq:
                last_seq, fresh_t = newest.seq, self.s.clock.now()
                continue
            if self.s.clock.now() - fresh_t >= self.stall_s:
                await self._screen_stalled()
                return

    async def _screen_stalled(self) -> None:
        """End Live because the client stopped sending screen frames.

        The reason names the provider and goes through `redact` like every
        other one that reaches a client (proxy passwords and URL credentials
        are scrubbed), and it is emitted before the session lets go, so the
        client is told why Live ended instead of keeping a session that cannot
        see anything.

        Only the session's own agent may do this: one that was replaced while
        it was ending must not stop the replacement or report it closed."""
        if self.s.live is not self:
            return
        reason = redact(f"Live screen stopped: no screen frame for {self.stall_s:.0f} s from {self.backend.name}")[:300]
        self.metrics.errors.append(reason)
        try:
            await self.s.emit("live.state", on=False, provider=redact(self.backend.name), error=reason)
        finally:
            if self.s.live is self:
                await self.s.live_stop(notify=False)

    def _crop(self, f: Frame, img: Image.Image, box) -> tuple[Frame, str]:
        x0, y0, x1, y1 = box
        pad = 24
        x0, y0 = max(0, x0 - pad), max(0, y0 - pad)
        x1, y1 = min(img.width, x1 + pad), min(img.height, y1 + pad)
        buf = BytesIO()
        img.crop((x0, y0, x1, y1)).save(buf, "JPEG", quality=75)
        note = f"Screen update: only the region x={x0} y={y0} w={x1 - x0} h={y1 - y0} of the {img.width}x{img.height} screen changed; this image is that region."
        return Frame(
            buf.getvalue(), x1 - x0, y1 - y0, f.t, seq=f.seq, meta=dict(f.meta, crop=[x0, y0, x1 - x0, y1 - y0])
        ), note

    async def _events(self) -> None:
        try:
            async for ev in self.backend.events():
                try:
                    await self._on_event(ev)
                except asyncio.CancelledError:
                    raise
                except Exception as exc:
                    self.metrics.errors.append(f"{type(exc).__name__}: {exc}"[:200])
                if ev.kind == "closed" or self.closed:
                    break
        except Exception as exc:
            # The stream itself failed, without a closed event.
            self.metrics.errors.append(f"events: {type(exc).__name__}: {exc}"[:200])
        # However the stream ended, no reply or tool call can arrive any more.
        if self.s.live is self and not self.closed:
            await self.s.live_stop(disconnected=True)

    async def _on_event(self, ev: LiveEvent) -> None:
        s = self.s
        if ev.kind == "tool_call":
            if ev.call_id and (ev.call_id in self._tool_tasks or ev.call_id in self._answered):
                # The same call again (a reconnect that resends it): never a
                # second click. A running call answers when it finishes.
                self.repeated_calls += 1
                self.trace.append({"t": round(s.clock.now(), 3), "repeated_call": ev.name})
                if ev.call_id in self._answered:
                    await self._reply(ev, self._answered[ev.call_id])
                return
            t = asyncio.create_task(self._tool(ev))
            self.tasks.add(t)
            if ev.call_id:
                self._tool_tasks[ev.call_id] = t

            def _done(task: asyncio.Task, cid: str = ev.call_id) -> None:
                self.tasks.discard(task)
                if cid:
                    self._cancelled_calls.discard(cid)
                    # Cancelled before it answered: still never run again.
                    self._answered.setdefault(cid, {"ok": False, "error": "cancelled"})
                    if self._tool_tasks.get(cid) is task:
                        self._tool_tasks.pop(cid, None)

            t.add_done_callback(_done)
        elif ev.kind == "tool_cancel":
            for cid in ev.args.get("ids") or ():
                cid_str = str(cid)
                task = self._tool_tasks.get(cid_str)
                if task is not None and not task.done():
                    self._cancelled_calls.add(cid_str)
                    task.cancel()
        elif ev.kind == "transcript_in":
            self.user_text = (self.user_text + ev.text) if not ev.final else ev.text
            self.trace.append({"t": round(s.clock.now(), 3), "user": self.user_text[-200:]})
            await s.emit("live.transcript", role="user", text=self.user_text[-400:], final=ev.final)
        elif ev.kind == "transcript_out":
            self.agent_text += ev.text
            await s.emit("live.transcript", role="agent", text=self.agent_text[-400:], final=False)
        elif ev.kind == "audio_out":
            if self.speak:
                await s.emit_media(3, ev.audio)
        elif ev.kind == "activity":
            self.metrics.speech_events.append((s.clock.now(), ev.active))
            self.trace.append({"t": round(s.clock.now(), 3), "vad": "start" if ev.active else "end"})
            if ev.active:
                self.user_text = ""
            await s.emit("live.activity", who="user", active=ev.active)
        elif ev.kind == "interrupted":
            # Discard the partial reply before either turn_complete or the next reply arrives.
            self.agent_text = ""
            self.metrics.interrupts += 1
            await s.emit("live.activity", who="agent", active=False, interrupted=True)
        elif ev.kind == "turn_complete":
            if self.agent_text.strip():
                self.trace.append({"t": round(s.clock.now(), 3), "agent": self.agent_text[-200:]})
                await s.emit("live.transcript", role="agent", text=self.agent_text[-400:], final=True)
            self.agent_text = ""
        elif ev.kind == "usage" and ev.usage:
            self.metrics.usage.add(ev.usage)
        elif ev.kind == "error":
            self.metrics.errors.append(ev.text[:200])

    # ------------------------------------------------------------------- tools
    async def _tool(self, ev: LiveEvent) -> None:
        t0 = self.s.clock.now()
        self.last_tool_t = t0
        handler = {
            "act": self.tool_act,
            "find": self.tool_find,
            "check": self.tool_check,
            "say": self.tool_say,
            "task": self.tool_task,
            "draw": self.tool_draw,
        }.get(ev.name)
        try:
            result = await handler(**ev.args) if handler else {"ok": False, "error": f"unknown tool {ev.name}"}
        except asyncio.CancelledError:
            if ev.call_id in self._cancelled_calls:
                self._cancelled_calls.discard(ev.call_id)
                raise
            result = {"ok": False, "cancelled": True, "error": "stopped by the user"}
            await self._reply(ev, result)
            raise
        except TypeError as exc:
            result = {"ok": False, "error": f"bad arguments: {exc}"[:200]}
        except Exception as exc:
            result = {"ok": False, "error": f"{type(exc).__name__}: {exc}"[:200]}
        done = self.s.clock.now()
        self.last_tool_t = done
        self.metrics.tool_calls.append(
            {"t": t0, "done_t": done, "name": ev.name, "args": ev.args, "ok": bool(result.get("ok", True))}
        )
        self.trace.append(
            {"t": round(t0, 3), "ms": round((done - t0) * 1000), "tool": ev.name, "args": ev.args, "result": result}
        )
        await self._reply(ev, result)

    async def _reply(self, ev: LiveEvent, result: dict) -> None:
        if ev.call_id:
            self._answered[ev.call_id] = result
            while len(self._answered) > 64:
                self._answered.pop(next(iter(self._answered)))
        try:
            await self.backend.send_tool_result(ev.call_id, ev.name, result)
        except Exception as exc:
            self.metrics.errors.append(f"tool reply: {exc}"[:200])

    def _ref(self, found: Found) -> str:
        key = f"t{len(self.refs) + 1}"
        self.refs[key] = found
        return key

    async def tool_find(self, target: str = "") -> dict:
        f = await self.resolver.find(target, wait_s=0.6)
        if isinstance(f, Ambiguous):
            return {"ok": False, "found": False, "error": f.message}
        if f is None:
            return {"ok": True, "found": False, "target": target}
        await self.s.emit(
            "ink.draw",
            shape="circle",
            params={"x": f.x - 14, "y": f.y - 14, "w": 28, "h": 28},
            color="#4285ff",
            ttl_ms=900,
        )
        return {"ok": True, "found": True, "ref": self._ref(f), "label": f.label, "via": f.via}

    async def _resolve_line(self, line: str) -> tuple[str | None, str | None]:
        """Replace @"target" / @tN with coordinates. Returns (line, error)."""
        m_verb = _VERB.match(line)
        verb = VERB_ALIASES.get(m_verb.group(1).lower(), m_verb.group(1).lower()) if m_verb else ""
        resolved = line
        matched: list[str] = []
        self._last_resolved_targets = matched
        if verb in REF_VERBS and REF.search(resolved):
            parts: list[str] = []
            pos = 0
            target_at = len(line) - len(line[m_verb.end() :].lstrip())
            for m in REF.finditer(resolved):
                if verb == "point" and m.start() != target_at:
                    continue
                parts.append(resolved[pos : m.start()])
                desc = m.group(1) or m.group(2)
                if desc:
                    f = await self.resolver.find(desc)
                    if isinstance(f, Ambiguous):
                        return None, f.message
                    if f is None:
                        return None, f"could not find {desc!r} on screen"
                    self._ref(f)
                else:
                    f = self.refs.get(m.group(3))
                    if f is None:
                        return None, f"unknown ref {m.group(3)}"
                matched.append(f"{f.label} ({f.x},{f.y})")
                parts.append(f"{f.x} {f.y}")
                pos = m.end()
            parts.append(resolved[pos:])
            resolved = "".join(parts)
        frame = self.s.ring.newest()
        p = parse_line(resolved, width=frame.width if frame else None, height=frame.height if frame else None)
        if isinstance(p, Rejected):
            return None, f"bad line {line!r}: {p.reason}"
        if p is None:
            hint = (
                ' (use @"description", a find ref like @t1, or open "App Name" to focus an app)'
                if re.search(r"@\d", line)
                else ""
            )
            return None, f"not a command: {line!r}{hint}"
        if p.verb in POINTER:
            pts = (
                [(p.args["x1"], p.args["y1"]), (p.args["x2"], p.args["y2"])]
                if p.verb == "drag"
                else [(p.args["x"], p.args["y"])]
            )
            for x, y in pts:
                near = any(
                    abs(f.x - x) <= RAW_TOLERANCE_PX and abs(f.y - y) <= RAW_TOLERANCE_PX for f in self.refs.values()
                )
                if not near:
                    return (
                        None,
                        f'{line!r}: use @"description", a find ref like @t1, or open "App Name" to focus an app — not raw coordinates',
                    )
        return resolved, None

    async def tool_act(self, lines: list[str] | str = ()) -> dict:
        if isinstance(lines, str):
            lines = [l for l in lines.splitlines() if l.strip()]
        if not lines:
            return {"ok": False, "error": "no lines"}
        # Refuse an oversized batch before taking the turn or sending a line.
        # Running only its first lines and reporting success would make the
        # model retry the whole batch and repeat the part that already ran.
        if len(lines) > ACT_LINE_LIMIT:
            return {"ok": False, "done": [], "error": f"act accepts at most {ACT_LINE_LIMIT} lines. No lines ran."}
        batch = tuple(lines)  # the checked batch, unchanged across awaits
        done: list[str] = []
        targets: list[str] = []
        denials = self.denials
        async with self.act_lock:
            if self.denials != denials:
                return {"ok": False, "done": done, "error": QUEUED_AFTER_DENY}
            # One turn for the whole batch: a typed request, an instant
            # command or a delegated task cannot start between two lines
            # (while the next target is looked up) and act in the middle.
            with self.s.live_turn() as held:
                if not held:
                    return {
                        "ok": False,
                        "done": done,
                        "error": "busy: another action is running (task stop to cancel it)",
                    }
                for line in batch:
                    if getattr(self, "closed", False):
                        return {"ok": False, "done": done, "error": "stopped: Live is off"}
                    self._last_resolved_targets = []
                    resolved, err = await self._resolve_line(line.strip())
                    if err:
                        return {"ok": False, "done": done, "error": err}
                    targets.extend(self._last_resolved_targets)
                    out = await self.s.live_act([resolved])
                    status = out[-1] if out else "no result"
                    done.append(status)
                    self.last_act_t = self.s.clock.now()
                    if act_failed(status):
                        if act_denied(status):
                            self.denials += 1
                        res: dict[str, Any] = {"ok": False, "done": done, "error": status}
                        if targets:
                            res["targets"] = targets
                        return res
        res = {"ok": True, "done": done}
        if targets:
            res["targets"] = targets
        return res

    async def tool_draw(self, lines: list[str] | str = ()) -> dict:
        """Draw lines only (draw.py), through the same path as act: the brain's
        draw limits, the client's checks. @"target" becomes its centre."""
        if isinstance(lines, str):
            lines = [l for l in lines.splitlines() if l.strip()]
        if not lines:
            return {"ok": False, "error": "no lines"}
        frame = self.s.ring.newest()
        ready: list[str] = []
        for line in lines[:12]:
            line = line.strip()
            while m := REF.search(line):
                desc = m.group(1) or m.group(2)
                f = await self.resolver.find(desc) if desc else self.refs.get(m.group(3))
                if isinstance(f, Ambiguous):
                    return {"ok": False, "error": f.message}
                if f is None:
                    return {"ok": False, "error": f"could not find {desc or m.group(3)!r} on screen"}
                if desc:
                    self._ref(f)
                line = line[: m.start()] + f"{f.x} {f.y}" + line[m.end() :]
            p = parse_line(line, width=frame.width if frame else None, height=frame.height if frame else None)
            if not isinstance(p, Command) or p.verb not in draw.ALL_DRAW_VERBS:
                reason = p.reason if isinstance(p, Rejected) else "not a draw line"
                return {"ok": False, "error": f"{line!r}: {reason}"}
            ready.append(p.raw)
        denials = self.denials
        async with self.act_lock:
            if self.denials != denials:
                return {"ok": False, "done": [], "error": QUEUED_AFTER_DENY}
            out = await self.s.live_act(ready)
            if any(act_denied(o) for o in out):
                self.denials += 1
        failed = any(
            o.startswith("busy") or act_failed(o) or (_trailing_group(o) or "").startswith("not drawn") for o in out
        )
        return {"ok": not failed, "done": out}

    def _held_error(self) -> str:
        msg = getattr(self.s, "held_message", None)
        out = msg() if callable(msg) else None
        return out if isinstance(out, str) else "held: screen frames are held"

    async def tool_check(self, question: str = "") -> dict:
        frame = self.s.ring.newest()
        if getattr(self.s, "frames_held", None) is not None or (frame is not None and self.frame_held(frame)):
            return {"ok": False, "error": self._held_error()}
        if self.act_lock.locked() or self.last_act_t is not None:
            # A backend can send act and check together. Wait for the action
            # to finish without holding the action lock while the screen catches up,
            # or wake immediately if a privacy hold starts (#3510).
            def ready(f: Frame) -> bool:
                if getattr(self.s, "frames_held", None) is not None:
                    return True
                return not self.act_lock.locked() and (self.last_act_t is None or f.t > self.last_act_t + 0.15)

            waited = await self.s.ring.wait_for(ready, timeout=1.2)
            frame = self.s.ring.newest()
            if getattr(self.s, "frames_held", None) is not None or (frame is not None and self.frame_held(frame)):
                return {"ok": False, "error": self._held_error()}
            if waited is None:
                return {"ok": False, "error": "no fresh screen frame after the action"}
        if frame is None:
            return {"ok": False, "error": "no screen frame"}
        if self.frame_held(frame):
            return {"ok": False, "error": self._held_error()}
        q = Question(name="check", kind="predicate", instructions=question or "Is the task done?")
        async with asyncio.timeout(8):
            answers = await self.decider.decide([q], images=[frame])
        self.metrics.decisions += 1
        p = answers[0].probability if answers else None
        if p is None:
            return {"ok": False, "error": "no answer"}
        return {"ok": True, "answer": "yes" if p >= 0.5 else "no", "probability": round(p, 2)}

    async def tool_say(self, text: str = "") -> dict:
        await self.s.emit("say", text=text[:300])
        return {"ok": True}

    async def tool_task(self, op: str = "status", text: str = "") -> dict:
        s = self.s
        if op == "delegate":
            if not text.strip():
                return {"ok": False, "error": "delegate needs text"}
            from ..tasks import queue as task_queue

            if task_queue.split(text) is None:
                text = full_delegate_text(text, getattr(self, "user_text", ""))
                url = wikipedia_url_hint(text)
                if url:
                    text = f"{text}\nOpen this exact URL directly first: {url}"
            try:
                # The live model wrote this text: never a user task for memory.
                t = await s.start(text, user=False)
            except ValueError as exc:
                # A planner job already holds the turn ("open Safari" still
                # looping, say): the new request used to die here as a bare
                # "busy" error the voice model could only apologise for, and
                # no task was ever created for it. Queue it behind the job
                # instead. Never queue while stopping, paused, or guard-tripped.
                job = getattr(s, "job", None)
                can_queue = (
                    "busy" in str(exc).lower()
                    and job is not None
                    and not job.done()
                    and not getattr(s, "acting", False)
                    and not getattr(s, "stopping", False)
                    and getattr(s, "status", None) != "Paused"
                    and not s.guard_tripped()
                )
                if not can_queue:
                    return {"ok": False, "error": str(exc)}
                watcher = asyncio.create_task(self._queued_delegate(text.strip()))
                self.tasks.add(watcher)
                watcher.add_done_callback(self.tasks.discard)
                return {
                    "ok": True,
                    "queued": True,
                    "note": (
                        "another task is still running; this one is queued and will start "
                        "when it ends. Tell the user it is queued, not started yet."
                    ),
                }
            self._delegate = s.job
            self._delegate_list = getattr(s, "list_job", None) if t.get("list") else None
            watcher = asyncio.create_task(self._watch_delegate(t["task_id"], s.job, listed=t.get("list")))
            self.tasks.add(watcher)
            watcher.add_done_callback(self.tasks.discard)
            out = {
                "ok": True,
                "task_id": t["task_id"],
                "state": t["state"],
                "note": "the planner is working; you will get a note when it ends",
            }
            if t.get("list"):
                out["list"] = t["list"]
            return out
        if op == "add":
            t = s.tasks.add(text)
            await s.publish_tasks()
            return {"ok": True, "task_id": t.id}
        if op == "stop":
            await s.stop()
            return {"ok": True}
        return {"ok": True, "tasks": [s.describe(t) for t in s.tasks.recent(8)]}

    async def _queued_delegate(self, text: str) -> None:
        """Start a delegation that arrived while a planner job held the turn,
        then report its end like a delegate that started right away."""
        s = self.s
        while not self.closed:
            if getattr(s, "stopping", False) or getattr(s, "status", None) == "Paused" or s.guard_tripped():
                return
            job = getattr(s, "job", None)
            if (job is None or job.done()) and not getattr(s, "acting", False):
                break
            await asyncio.sleep(0.25)
        if self.closed or getattr(s, "stopping", False) or getattr(s, "status", None) == "Paused" or s.guard_tripped():
            return
        try:
            t = await s.start(text, user=False)
        except Exception as exc:
            try:
                await self.backend.send_text(f"[queued task did not start: {str(exc)[:160]}]")
            except Exception:
                pass
            return
        self._delegate = getattr(s, "job", None)
        await self._watch_delegate(t["task_id"], self._delegate)

    async def _watch_delegate(
        self, task_id: int, job: asyncio.Task | None = None, listed: list[int] | None = None
    ) -> None:
        s = self.s
        if not listed:
            if job is None:
                job = s.job
            if job is not None:
                # Only the session should cancel the job, not the watcher.
                await asyncio.shield(asyncio.gather(job, return_exceptions=True))
            d = s.describe(s.tasks.get(task_id))
            note = (d.get("notes") or [""])[-1]
            await self.backend.send_text(
                f"[Freefall note] Delegated task #{task_id} ended ({d['state']}): {note}"[:500]
            )
            return
        runner = getattr(s, "list_job", None)
        try:
            if runner is not None:
                await asyncio.shield(runner)
        except asyncio.CancelledError:
            if runner is not None and not runner.done():
                runner.cancel()
            if getattr(s, "list_job", None) is runner and s.job is not None and not s.job.done():
                s.job.cancel()
            raise
        except Exception:
            pass
        parts = []
        for tid in listed:
            if (t := s.tasks.get(tid)) is None:
                continue
            d = s.describe(t)
            note = (d.get("notes") or [""])[-1]
            parts.append(f"#{tid} {d['state']}" + (f": {note}" if note else ""))
        await self.backend.send_text(("[Freefall note] Delegated task list ended. " + "; ".join(parts))[:500])

    # ----------------------------------------------------------------- report
    def summary(self) -> dict[str, Any]:
        m = self.metrics
        mins = max(1e-6, (self.s.clock.now() - m.started_t) / 60)
        return {
            "provider": self.backend.name,
            "frames_sent": m.frames_sent,
            "frames_per_min": round(m.frames_sent / mins, 1),
            "crops_sent": m.crops_sent,
            "audio_s": round(m.audio_s, 1),
            "tool_calls": len(m.tool_calls),
            "usage": json.loads(json.dumps(m.usage.__dict__)),
            "cost_usd": round(m.usage.cost(self.backend.model), 5),
            "resolver": dict(self.resolver.stats),
            "decisions": m.decisions,
            "interrupts": m.interrupts,
            "errors": m.errors[-5:],
        }
