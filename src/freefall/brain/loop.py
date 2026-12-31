"""The planner loop.

Per turn: take the newest frame, build context, stream the model, parse each
complete line and push it onto a dispatch queue while the model keeps
writing. A single dispatcher task runs safety -> executor in order. After the
stream ends, wait for the screen to react, then start the next turn with the
newest frame, held modifiers and confirmed commands.
"""

from __future__ import annotations

import asyncio
from io import BytesIO
import math
import re
import sys
import time
from collections import Counter
from contextlib import nullcontext
from dataclasses import dataclass, field, replace
from typing import Any, Callable, Iterable, Protocol, TextIO

from ..act.events import HeldState, OSEvent
from ..act.executor import ExecResult
from ..act.focus import FrontApp, FrontTarget, bring_to_front, read_front_target, target_pid
from ..act.mapping import Mapping
from ..capture.ring import shows_after
from ..clock import ActionTiming, SessionClock
from .. import draw, named_press
from ..commands import (
    GUIDE_VERBS,
    MAX_LABEL_CHARS,
    MAX_STROKE_POINTS,
    MAX_STROKES_PER_TURN,
    MUTATING,
    NAMED_VERB,
    NORM1000,
    Command,
    LineParser,
    Rejected,
    action_key,
    coordinate_space,
    element_name,
    element_describe,
    element_role,
    element_text,
    parse_line,
    quote,
)
from ..decide import base as dq
from ..decide.base import Decider
from ..elements import ElementTable
from ..instant import is_browser
from ..open_links import SCHEME
from ..providers import planner_tools
from ..providers.base import (
    Message,
    Provider,
    ProviderError,
    blip_delay,
    certificate_failure,
    next_step,
    unreadable_reply,
)
from ..redact import error_text
from ..safety.gate import (
    AX_FOCUS_FAILED,
    CHORD_MODIFIERS,
    FOCUS_KEYS,
    LINE_BREAKS,
    MODIFIER_KEYS,
    TEXT_VERBS,
    SafetyGate,
    Verdict,
    _unside,
    leaves_field_at,
    search_or_address_field,
    typed_key,
)
from ..safety.acting import acting
from ..safety.killswitch import KillSwitch
from ..tasks import TaskStore
from ..telemetry import Telemetry
from ..types import Frame
from ..platforms import resolve_platform
from . import done_proof, done_recheck, done_state, readback, recover, settle, table_proof
from .escalation import Escalation
from .memory import InMemoryRecallStore, RollingMemory, parse_recall_directive, sample_motion_frames
from .prompt import build_context, plain_note, system_prompt
from .redraw import REDRAW_QUIET_S, REDRAW_WAIT_S, band_changed
from .reflector import PostActionReflector, ReflectionDecision, ReflectionInterrupted, _collect_stream
from .state_diff import TurnStateSnapshot, format_state_diff, snapshot_turn_state
from .stream_guard import StreamGuard

QUESTION_TASK = re.compile(
    r"^\W*(?:(?:hey|hi|ok|okay|so|please)\b\W*)*"
    r"(?:what|what's|whats|which|who|whose|where|why|how|when|is|are|does|do|did|explain|describe|tell me|identify)\b",
    re.IGNORECASE,
)

MAX_HIST_LINE_CHARS = 140
MAX_HIST_ASSISTANT_CHARS = 600
MAX_DIFF_CMDS_CHARS = 200
DECIDE_TIMEOUT_S = 8.0
AD_HOLDS_MAX = 2
TURN_WAIT_S = 1.0
RESULTS_WAIT_S = 6.0
TABLE_FRAME_WAIT_S = 0.5
LINK_ROLES = frozenset({"AXLink", "link"})
RETURN_KEYS = frozenset({"return", "enter"})
ROW_CHANGED_NOTE = ", the row's look changed after the press"
ROW_UNCHANGED_NOTE = ", no change was seen at the row yet"
SETTINGS_PANES = frozenset(
    p.casefold()
    for p in (
        "Wi-Fi",
        "Bluetooth",
        "Network",
        "Notifications",
        "Sound",
        "Focus",
        "Screen Time",
        "General",
        "Appearance",
        "Accessibility",
        "Control Center",
        "Siri",
        "Apple Intelligence & Siri",
        "Privacy & Security",
        "Desktop & Dock",
        "Displays",
        "Wallpaper",
        "Screen Saver",
        "Battery",
        "Energy",
        "Lock Screen",
        "Touch ID & Password",
        "Login Password",
        "Users & Groups",
        "Passwords",
        "Internet Accounts",
        "Game Center",
        "Wallet & Apple Pay",
        "Keyboard",
        "Mouse",
        "Trackpad",
        "Printers & Scanners",
        "Date & Time",
        "Storage",
        "Software Update",
        "Sharing",
        "Time Machine",
        "Login Items",
        "Language & Region",
        "AirDrop & Handoff",
        "Spotlight",
        "VPN",
    )
)
SETTINGS_PANE_UNLISTED = (
    'The "{name}" pane has no row in the element list: the sidebar shows only part of its panes. Type '
    '"{name}" into the Settings search field{field} and press its result, rather than pressing that name again.'
)


@dataclass
class RowRedraw:
    """A click on a page's text row the next turn waits on (redraw.py)."""

    rect: tuple[int, int, int, int]
    click: tuple[int, int] | None
    before: Frame | None
    ack_t: float
    index: int


def _el_key(el: dict) -> tuple:
    return (el.get("role"), el.get("x"), el.get("y"), el.get("w"), el.get("h"))


def element_report(cmd: Command, what: str, status: str) -> str:
    """An element line for the planner's history."""
    verb, past = {"el_press": ("press", "pressed"), "el_focus": ("focus", "focused")}.get(cmd.verb, ("", ""))
    if not verb:
        return f"{cmd.as_written} on {what}"
    if status.startswith("ok"):
        said = f"was {past}"
    elif status.startswith(("skipped", "denied")):
        said = f"was not {past}"
    else:
        said = f"{verb} failed" if status.startswith("error") else f"{verb} sent"
    return f"#{cmd.args['el']} {what} {said}"


def cut_short_app_list(table) -> bool:
    """The element table was cut short by the client and is an app's own window."""
    return bool(getattr(table, "truncated", False)) and not is_browser(getattr(table, "app", None) or "")


def settings_pane_unlisted(table, name: str) -> str | None:
    """For a press by name of a System Settings pane that no row shows."""
    app = (getattr(table, "app", None) or "").strip().casefold()
    if table is None or app not in ("system settings", "system preferences"):
        return None
    want = " ".join(str(name).split()).casefold()
    if want not in SETTINGS_PANES:
        return None
    field = ""
    for n, el in table.elements.items():
        shown = (el.get("value") if isinstance(el.get("value"), str) else "") or element_name(el)
        if " ".join(shown.split()).casefold() == want:
            return None
        if not field and el.get("role") == "AXSearchField":
            field = f" (#{n})"
    return SETTINGS_PANE_UNLISTED.format(name=" ".join(str(name).split()), field=field)


def _compact_history_lines(lines: list[str]) -> str:
    """Bounded text summary of emitted assistant command lines for multi-turn chat history."""
    out: list[str] = []
    used = 0
    for raw in lines[:12]:
        line = " ".join(str(raw).split())
        if not line:
            continue
        if len(line) > MAX_HIST_LINE_CHARS:
            line = line[: MAX_HIST_LINE_CHARS - 1].rstrip() + "…"
        sep = 1 if out else 0
        if used + sep + len(line) > MAX_HIST_ASSISTANT_CHARS:
            if not out:
                out.append(line[: MAX_HIST_ASSISTANT_CHARS - 1].rstrip() + "…")
            break
        out.append(line)
        used += sep + len(line)
    return "\n".join(out)


MAX_ANNOTATE_DIM = 8192


def _annotate_click_points(frame: Frame, pts: list[tuple[int, int]]) -> Frame | None:
    """Return an in-memory copy of `frame` with crisp red crosshairs at executed click
    pixels `pts`, or None when `pts` is empty or `frame.jpeg` is not a decodable image.
    Never modifies the original Frame, screen, or disk."""
    if not pts or not frame.jpeg or frame.width <= 0 or frame.height <= 0:
        return None
    try:
        from PIL import Image, ImageDraw

        with Image.open(BytesIO(frame.jpeg)) as im:
            w, h = im.size
            if w <= 0 or h <= 0 or w > MAX_ANNOTATE_DIM or h > MAX_ANNOTATE_DIM:
                return None
            rgb = im.convert("RGB")
        draw_ctx = ImageDraw.Draw(rgb)
        short_side = min(w, h)
        r = max(3, min(18, max(short_side // 50, min(10, short_side // 4))))
        arm = r + max(3, r // 2)
        gap = max(2, min(4, r // 3))
        dot = max(1, min(2, r // 4))
        for raw_x, raw_y in pts[-3:]:
            # Scale proportionally in the unlikely case JPEG size differs from frame meta.
            x = max(0, min(w - 1, round(raw_x * w / frame.width) if w != frame.width else raw_x))
            y = max(0, min(h - 1, round(raw_y * h / frame.height) if h != frame.height else raw_y))
            # White outer halo + vivid red ring + crosshair + vivid red center dot.
            draw_ctx.ellipse((x - r - 2, y - r - 2, x + r + 2, y + r + 2), outline=(255, 255, 255), width=3)
            draw_ctx.ellipse((x - r, y - r, x + r, y + r), outline=(255, 34, 34), width=2)
            for seg in (
                (x - arm, y, x - gap, y),
                (x + gap, y, x + arm, y),
                (x, y - arm, x, y - gap),
                (x, y + gap, x, y + arm),
            ):
                draw_ctx.line(seg, fill=(255, 255, 255), width=4)
                draw_ctx.line(seg, fill=(255, 34, 34), width=2)
            draw_ctx.ellipse((x - dot, y - dot, x + dot, y + dot), fill=(255, 34, 34))
        buf = BytesIO()
        rgb.save(buf, format="JPEG", quality=80)
        return replace(frame, jpeg=buf.getvalue())
    except Exception:
        return None


DEICTIC = re.compile(r"\b(this|that|these|those|here|there|it)\b", re.I)
# How long a run or batch that ends on an error, a cancel or a closed
# connection waits for the move back and release that let go of the mouse.
LET_GO_TIMEOUT_S = 3.0
# How long after a takeover the run waits for the user to stop typing before
# the next turn plans on a screen they are changing.
TAKEOVER_IDLE_S = 1.5
# The CLI input monitor's interrupt for a key the user pressed. While a
# terminal confirmation is open it is the user's answer, not a takeover.
# The Return (or keypad Enter) that closed the prompt can reach the monitor's
# callback a little late: for ANSWER_GRACE_S after the prompt closes only
# those keys are still the answer; any other key is a takeover.
ANSWER_KEY = "user key_down"
ANSWER_GRACE_S = 0.1
RETURN_KEYCODES = frozenset({0x0D}) if sys.platform == "win32" else frozenset({36, 76})
# The sink saw a stop after its last await before posting the line: the
# line was never sent (server/dispatch.py WireSink.execute).
STOPPED_BEFORE_SEND = "stopped_before_send"
# A keyboard line after a terminal confirmation whose target app could not be
# brought back to the front (issue #236): refused, nothing typed.
TARGET_NOT_IN_FRONT = "target app is not in front; nothing was typed"
# After an approved click while a refocus is due: how long to wait for the
# app it brings forward to read back as frontmost (_retarget).
RETARGET_WAIT_S = 0.5
# Apps a pending click is never typed into, without asking (lower case):
# password, authorization and Touch ID sheets, Gatekeeper and other system
# dialogs, notification alerts. CoreServicesUIAgent's real id is
# com.apple.coreservices.uiagent; both spellings are listed.
ADOPT_NEVER = frozenset(
    {
        "com.apple.securityagent",
        "com.apple.coreservicesuiagent",
        "com.apple.coreservices.uiagent",
        "com.apple.usernotificationcenter",
        "com.apple.localauthentication.uiagent",
        # Windows (the executable, as WindowsFrontApp.bundle_id names it)
        "credentialuibroker.exe",
        "consent.exe",
        "logonui.exe",
        "lockapp.exe",
        "smartscreen.exe",
    }
)
RETARGET_POLL_S = 0.05
# Bare keys that page or jump through a scrollable view: on their own they
# should move the screen, so a missing reaction is worth reporting (#1723 / #1663).
PAGING_KEYS = frozenset({"pageup", "pagedown", "home", "end"})

# A repeated click whose screen changed after it only where the screen was
# also seen changing on its own, before an action of the task (a clock, a
# spinner, an animated badge), away from where it landed and in an area
# smaller than replan_min_area of the frame, still counts as a repeat (#2607 / #95).
REPEAT_NEAR_PX = 48
REPEAT_CHANGE_LEVEL = 8
REPEAT_AREA_SLACK_PX = 16
REPEAT_QUIET_TURNS = 4
# Told when an inspect asks for the box of the last inspect and the box still
# shows the same picture (#2230).
INSPECT_REPEATED = (
    "inspect {box} shows the same picture as your last inspect of this region: nothing changed there, and "
    "another inspect of it will show nothing new. Do not inspect it again. Use what you already saw to take "
    "the next step this mode allows, or say what is still unclear."
)
# Mean grey-level difference (0-255, on a 32 x 32 thumbnail) under which two
# zooms of one box count as the same picture.
INSPECT_SAME_DIFF = 2.0

# Roles that keep keyboard focus once clicked or pressed (Return there
# submits the field's form or does nothing; it presses no button).
# "field" and "combobox": the roles the Rust clients (Windows, Linux) report.
TEXT_ROLES = {"AXTextField", "AXTextArea", "AXSearchField", "AXComboBox", "field", "combobox"}


def windows_button_press(cmd: Command, table) -> Command:
    """Choose a single route before safety assessment. Never retry a dispatched press as a click (#971)."""
    if table is None or cmd.verb != "click" or cmd.args.get("button") != "left" or cmd.args.get("count") != 1:
        return cmd
    x, y = cmd.args["x"], cmd.args["y"]
    hits = [
        (n, el)
        for n, el in table.elements.items()
        if el["x"] <= x < el["x"] + el["w"] and el["y"] <= y < el["y"] + el["h"]
    ]
    if len(hits) != 1:
        return cmd
    n, el = hits[0]
    if element_role(el) != "button" or not element_name(el) or not el.get("enabled", True):
        return cmd
    # Avoid split-button edges. Let the normal parser validate the table id and state.
    if abs(x - el["x"] - el["w"] / 2) > el["w"] / 4 or abs(y - el["y"] - el["h"] / 2) > el["h"] / 4:
        return cmd
    press = parse_line(f"press #{n}", elements=table, index=cmd.index)
    return replace(press, source=cmd.as_written) if isinstance(press, Command) else cmd


def moves_focus(cmd: Command) -> bool:
    """A line after which keyboard focus may be somewhere else: the client's
    last focus report no longer counts until a newer one arrives."""
    v, a = cmd.verb, cmd.args
    if v in ("el_focus", "el_type", "el_press", NAMED_VERB, "click", "double", "drag", "open", "type"):
        return True
    if v in ("hold", "release"):
        # Any key but a lone modifier: arrows, Escape, letters with a held
        # Cmd (a shortcut may open a window) all may move focus.
        return a.get("key") == "all" or a.get("key") not in MODIFIER_KEYS
    # Every press but plain modifiers: arrows move through a list or a
    # dialog's buttons, Escape closes a sheet, Cmd+N opens a window.
    return v == "press" and not set(a["keys"]) <= MODIFIER_KEYS


def sends_keys(cmd: Command) -> bool:
    """A line whose input goes to the app with keyboard focus: type, press
    (key combos included), `type #N`, `press #N` and holding a key. A release
    is left out: letting go must always work."""
    if cmd.verb in ("type", "press", "el_type", "el_press"):
        return True
    return cmd.verb == "hold" and cmd.args.get("key") != "mouse"


@dataclass
class BrainConfig:
    max_turns: int = 6
    max_seconds: float = 120.0
    max_tokens: int = 600
    planner_tools: str = "off"
    named_press: bool = True
    read_back: bool = False
    read_back_stop_on_change: bool = False
    frames_per_turn: int = 1
    app_response_timeout_s: float = 1.5
    dry_run: bool = True
    verify_done: bool = True
    done_threshold: float = 0.5  # step_done below this: keep going, or report unverified
    # After a turn that acted but did not say done, ask step_done about the
    # whole task while the next planner turn starts; at or above this the task
    # ends verified and that turn's commands never run. None disables it.
    early_done_threshold: float | None = 0.8
    # Bounded wait for the speculative early step_done check so a slow or
    # unreachable remote decider never freezes already-planned commands for 8 s.
    early_done_timeout_s: float = 2.5
    replan_check: bool | None = None  # default: on in live mode only
    replan_min_area: float = 0.02  # changes smaller than this share of the frame never trigger needs_replan
    show_events: bool = True
    # How the planner writes X Y: "auto" (the provider's convention), "pixels"
    # or "norm1000" (a 0-1000 grid, converted to the frame's pixels).
    coordinate_space: str = "auto"
    # The user's spoken language (ISO 639-1, "" = not set): a hint in the
    # planner prompt. Command words stay English whatever it is.
    language: str = ""
    # Guide mode: the teaching prompt, and every line outside GUIDE_VERBS is
    # refused here before the safety gate or the client sees it. A turn that
    # does not ask to inspect ends the run: the user acts next.
    guide: bool = False
    # The client's OS from session.create: macos, windows or linux. The
    # planner prompt names ctrl shortcuts instead of cmd off macOS.
    platform: str | None = None  # None: the brain's own OS (platforms.py)
    # The client draws every shape, the answer card and ink (capability
    # `draw`). Off: only point and the four v1 ink lines go out; other draw
    # lines are refused here with feedback.
    draw: bool = True
    # The model sees its own drawings in the screenshots (the client lets
    # the drawing layer into capture). The prompt says which marks are its own.
    draw_visible: bool = False
    # The Freefall app client runs the lines: it can `open "Name"` (prompt.py).
    app_client: bool = False
    # Background mode: input goes to one app's pid, so global shortcuts
    # (Spotlight, Start, the app switcher) never reach the system. They are
    # refused here with feedback, and the rest of that turn is skipped: its
    # typing would land in the target app instead.
    background: bool = False
    # The longest a run waits while the client holds screen frames (it
    # cannot hide a password field, or Accessibility is off) before it stops
    # and names the cause.
    frames_held_max_s: float = 30.0
    # Drive in Private mode (one shared app): keys go to that app's pid, so
    # system shortcuts and screenshot chords would do nothing or, posted to
    # the system, reach another app or copy the whole screen. Refused here
    # like Background's, with the rest of that turn.
    private_drive: bool = False
    # Adaptive reasoning (#1461): when on, planner turns run at
    # `reasoning_effort` ("none" when unset: measured ~150x faster TTFT on
    # local Qwen/oMLX) and escalate to `reasoning_effort_high` when the
    # deterministic risk words flag the task or the previous turn's gate
    # verdict was confirm/deny. Providers that cannot honour a per-call
    # effort ignore it. Off (default): today's fixed-effort behavior.
    adaptive_reasoning: bool = False
    reasoning_effort: str = ""
    reasoning_effort_high: str = "medium"
    # Windows built-in WinRT OCR grounding supplementing absent/sparse UIA tables.
    ocr_assist: bool = True
    # Prior turns within one task included as lightweight text-only user/assistant
    # chat messages before the current user turn (0 keeps legacy 2-message prompts).
    turn_history: int = 0
    # Attach the pre-action screenshot (Image 1) beside the current screen (Image 2)
    # when frames_per_turn == 1 and a previous mutating turn visibly changed the screen.
    compare_prev_frame: bool = True
    # Draw the last click's red crosshair directly onto the single current post-action
    # frame instead of sending 2 full-resolution images per turn.
    single_frame_crosshair: bool = False
    # Include a compact, privacy-safe structured state diff on turns 2+.
    state_diff: bool = True
    # Same-model System 2 post-action low-thinking reflector & milestone planner:
    # "auto" (enabled in live non-guide runs on real providers), "smart", "always", or "off".
    post_reflect: str = "auto"
    reflect_effort: str = "low"
    reflect_max_tokens: int = 2048
    fast_burst_max_turns: int = 8
    # Append-only KV-cache-friendly rolling context with 90%->50% hysteresis block compaction.
    rolling_memory: bool = False
    memory_max_tokens: int = 32768
    # Rescue command lines / JSON with thinking disabled when a reasoning model exhausts
    # max_tokens inside <think> without emitting final content.
    reasoning_rescue: bool = True


# macOS chords loginwindow handles even when posted to one app's process
# (verified: control+cmd+q sent to a single pid locks the screen): lock,
# log out, Force Quit, sleep, restart and shut down. Never sent in Background
# or Private Drive; the client refuses them in every acting mode too.
SESSION_COMBOS_MACOS = [
    {"control", "cmd", "q"},
    {"cmd", "shift", "q"},
    {"cmd", "option", "shift", "q"},
    {"cmd", "option", "escape"},
    {"cmd", "option", "shift", "escape"},
]

# Also handled by the system on macOS: the Dock, VoiceOver and the keyboard
# focus keys (menu bar, Dock, status menus).
SYSTEM_COMBOS_MACOS = [
    {"cmd", "option", "d"},
    {"cmd", "f5"},
    {"cmd", "option", "f5"},
    {"control", "f2"},
    {"control", "f3"},
    {"control", "f8"},
]

# Shortcuts the system handles, not the app in front, per platform. Key names
# are the parsed ones: win and super are `cmd`, alt is `option`, ctrl is
# `control`. control+space is left out on purpose: in an editor it is the
# app's own completion shortcut.
#
# `GLOBAL_EXACT_COMBOS` are matched with `fn`/`globe` ignored (so bare
# `win`/`super`, macOS `cmd+space`, and macOS system focus/VoiceOver/Dock
# shortcuts match without catching unrelated app-local chords like
# `cmd+shift+space` or `ctrl+shift+f2`); `GLOBAL_COMBOS` match any chord
# containing the listed keys so extra modifiers cannot slip past (e.g.
# Ctrl+Shift+Esc, Alt+Shift+Tab, Cmd+Shift+Tab, Win+Shift+S, Cmd+Option+Esc,
# Ctrl+Cmd+Q).
GLOBAL_EXACT_COMBOS = {
    "macos": [{"cmd", "space"}, {"cmd", "option", "space"}, *SYSTEM_COMBOS_MACOS],
    "windows": [{"cmd"}],
    "linux": [{"cmd"}],
}
GLOBAL_COMBOS = {
    "macos": [
        {"cmd", "tab"},
        *SESSION_COMBOS_MACOS,
    ],
    "windows": [
        *(
            {"cmd", k}
            for k in (
                "s",
                "q",
                "r",
                "e",
                "d",
                "m",
                "x",
                "i",
                "l",
                "v",
                "tab",
                "1",
                "2",
                "3",
                "4",
                "5",
                "6",
                "7",
                "8",
                "9",
            )
        ),
        {"control", "escape"},
        {"option", "tab"},
        {"option", "escape"},
    ],
    "linux": [
        {"cmd", "space"},
        {"cmd", "tab"},
        {"cmd", "l"},
        {"cmd", "d"},
        {"option", "tab"},
        {"option", "escape"},
        {"option", "f2"},
    ],
}


# Screenshot / screen-capture chords refused in Private Drive (save or copy the
# whole screen outside the shared app), matched by subset so adding control or
# another modifier cannot bypass them.
SCREENSHOT_COMBOS = {
    "macos": [{"cmd", "shift", k} for k in ("3", "4", "5")],
    "windows": [{"cmd", "shift", "s"}, {"cmd", "g"}, {"cmd", "option", "r"}],
    "linux": [],
}


def chord_keys(keys: Iterable[str]) -> set[str]:
    """The keys of a chord as compared: right-hand modifiers as left, fn and
    globe dropped (only control, cmd, option, shift and the main key count)."""
    return {_unside(k) for k in keys} - {"fn", "globe"}


def _shortcut_chords(cmd: Command, held: Iterable[str] = ()) -> list[set[str]]:
    """Key chords `cmd` puts down together with keys already held (`hold`
    earlier in the run, or keys the client reports down). Mirrors
    `SafetyGate.keys_down` / `SafetyGate.closes` so splitting a shortcut
    across `hold` and `press`, `hold`, or `type` cannot slip past."""
    held_keys = chord_keys(held) - {"mouse"}
    if cmd.verb == "press":
        return [chord_keys(cmd.args["keys"]) | held_keys]
    if cmd.verb == "hold" and cmd.args.get("key") != "mouse":
        return [chord_keys([str(cmd.args["key"])]) | held_keys]
    if cmd.verb in TEXT_VERBS and (held_keys & CHORD_MODIFIERS):
        return [held_keys | {"escape" if ch == "\x1b" else typed_key(ch)} for ch in cmd.args["text"]]
    return []


def private_drive_shortcut(cmd: Command, platform: str | None = None, held: Iterable[str] = ()) -> bool:
    """True for a line Private Drive refuses: a system-wide shortcut, a
    screenshot chord, or on Windows any Windows-key chord (whether sent in one
    `press` or split across `hold` and `press`/`hold`/`type`)."""
    if global_shortcut(cmd, platform, held=held):
        return True
    os_name = resolve_platform(platform)
    chords = _shortcut_chords(cmd, held)
    if os_name == "windows" and any("cmd" in keys for keys in chords):
        return True
    combos = SCREENSHOT_COMBOS[os_name]
    return any(c <= keys for keys in chords for c in combos)


def global_shortcut(cmd: Command, platform: str | None = None, held: Iterable[str] = ()) -> bool:
    """True for a system-wide shortcut on this platform (such as cmd+space on
    macOS, win/win+* or alt+tab on Windows, or super/alt+tab on Linux),
    including chords formed with held keys."""
    os_name = resolve_platform(platform)
    exact = GLOBAL_EXACT_COMBOS[os_name]
    subset = GLOBAL_COMBOS[os_name]
    for keys in _shortcut_chords(cmd, held):
        if keys in exact or any(c <= keys for c in subset):
            return True
    return False


_APP_ALIASES: tuple[frozenset[str], ...] = (
    frozenset({"browser", "web browser", "default browser", "internet browser", "浏览器", "默认浏览器", "网页浏览器"}),
    frozenset({"microsoft edge", "edge", "msedge", "微软浏览器", "edge浏览器"}),
    frozenset({"google chrome", "chrome", "谷歌浏览器"}),
    frozenset({"mozilla firefox", "firefox", "火狐浏览器"}),
    frozenset({"brave", "brave browser"}),
    frozenset({"visual studio code", "vscode", "code"}),
    frozenset({"windows terminal", "windowsterminal", "terminal", "wt"}),
    frozenset({"calculator", "calc", "calculatorapp", "计算器"}),
    frozenset({"notepad", "记事本"}),
    frozenset({"paint", "mspaint", "画图"}),
    frozenset({"explorer", "file explorer", "files", "文件资源管理器"}),
    frozenset({"word", "microsoft word", "winword"}),
    frozenset({"excel", "microsoft excel"}),
    frozenset({"powerpoint", "microsoft powerpoint", "powerpnt"}),
    frozenset({"outlook", "microsoft outlook", "olk"}),
    frozenset({"settings", "system settings", "systemsettings", "设置"}),
)


def _canonical_open_target(raw: str) -> str:
    """Normalize an `open` target so aliases ("Microsoft Edge", "Edge", "msedge")
    collapse to one repeat-guard key while URLs keep case-sensitive paths."""
    stripped = raw.strip()
    if SCHEME.match(stripped):
        scheme, sep, rest = stripped.partition("://")
        if sep:
            authority, slash, path = rest.partition("/")
            norm_path = path.rstrip("/")
            return f"{scheme.lower()}://{authority.lower()}" + (f"/{norm_path}" if norm_path else "")
        return stripped.lower()
    base = stripped.lower().removesuffix(".app").removesuffix(".exe").strip()
    for group in _APP_ALIASES:
        if base in group:
            return min(group)
    return base


def _redacted_action(cmd: Command) -> str:
    """Human-readable command line with typed strings redacted for feedback, diff hints, and logs."""
    return "type [redacted]" if cmd.verb in ("type", "el_type") else cmd.as_written


def _parse_click_key(key: str) -> tuple[str, int, int, tuple[str, ...]] | None:
    parts = key.split()
    if len(parts) < 3 or parts[0] not in ("click", "double"):
        return None
    try:
        x, y = int(parts[1]), int(parts[2])
    except ValueError:
        return None
    tail = tuple(parts[3:])
    if parts[0] == "click" and not tail:
        tail = ("left",)
    return (parts[0], x, y, tail)


def _osc_keys_match(a: list[str], b: list[str], *, tol: int = 4) -> bool:
    """True when two turn action-key lists match exactly, or differ only by small
    (<= `tol`) coordinate jitter on identical click/double commands."""
    if len(a) != len(b):
        return False
    for ka, kb in zip(a, b):
        if ka == kb:
            continue
        pa, pb = _parse_click_key(ka), _parse_click_key(kb)
        if pa is None or pb is None or pa[0] != pb[0] or pa[3] != pb[3]:
            return False
        if max(abs(pa[1] - pb[1]), abs(pa[2] - pb[2])) > tol:
            return False
    return True


def _repeat_key(cmd: Command) -> str:
    """Normalized repeat-guard key for a mutating command (#2306 + alias normalization)."""
    if cmd.verb == "open":
        return f"open:{_canonical_open_target(cmd.args['text'])}"
    if cmd.verb == "type":
        return f"type:{cmd.args['text']}"
    if cmd.verb == "el_type":
        el = cmd.args.get("element")
        target = (el.get("role"), element_name(el)) if isinstance(el, dict) else cmd.args.get("el")
        return f"el_type:{target!r}:{cmd.args['text']}"
    if (
        cmd.verb in ("click", "double")
        and isinstance(cmd.args.get("x"), (int, float))
        and isinstance(cmd.args.get("y"), (int, float))
    ):
        btn = cmd.args.get("button", "left")
        return f"{cmd.verb} {int(round(cmd.args['x']))} {int(round(cmd.args['y']))} {btn}"
    return action_key(cmd)


def _same_named_app(target: str, front: str) -> bool:
    """True when `target` and `front` name the exact same app (or known alias),
    without the folder-in-Explorer wildcard of `same_app`."""
    t = target.strip()
    f = front.strip()
    if not (t and f) or SCHEME.match(t):
        return False
    a = _canonical_open_target(t)
    b = _canonical_open_target(f)
    return bool(a and b and a == b)


def same_app(opened: str, front: str) -> bool:
    """Is `front` (the frontmost app's name) what `open "opened"` asked for?
    Loose: "Chrome" matches "Google Chrome", "Microsoft Edge" matches "msedge";
    a folder opens in Finder or File Explorer."""
    a = opened.strip().lower().removesuffix(".app").removesuffix(".exe").strip()
    b = front.strip().lower().removesuffix(".app").removesuffix(".exe").strip()
    if not (a and b):
        return False
    if a in b or b in a or b in ("finder", "explorer", "file explorer"):
        return True
    return any(a in group and b in group for group in _APP_ALIASES)


@dataclass
class RunResult:
    status: str  # done | asked | unverified | max_turns | timeout | stopped | stuck | error
    summary: str = ""
    turns: int = 0
    commands: int = 0
    timings: list[ActionTiming] = field(default_factory=list)
    error: str | None = None
    verified_p: float | None = None  # step_done probability when the model said done
    # status "error": the provider's name ("openai:gpt-6-luna") when the model
    # call itself failed (bad key, rate limit, network, a reply that could not
    # be read); "" for any other failure.
    failed_model: str = ""
    stuck_reason: str | None = None


class Printer:
    def __init__(self, clock: SessionClock, out: TextIO | None = None):
        self.clock = clock
        self.out = out or sys.stdout

    def __call__(self, msg: str) -> None:
        self.out.write(f"[{self.clock.now():7.3f}] {msg}\n")
        self.out.flush()

    def raw(self, msg: str) -> None:
        self.out.write(msg + "\n")
        self.out.flush()


def _mono_to_session(clock: SessionClock, mono: float | None) -> float | None:
    return None if mono is None else clock.from_mono(mono)


def _ended_early(timing, parser: LineParser, mouse_held: bool = False, rejected: bool = False) -> bool:
    """The reply did not end normally (no stop event, or a non-finish stop reason),
    and the unfinished last line in `parser` would act, end the run without a
    closing quote, or quote back a content-filtered line (#1970)."""
    if getattr(timing, "finished", None) is not False or not parser.buffer.strip():
        return False
    probe = replace(parser, prose=[])
    for p in probe.flush():
        if isinstance(p, Command) and (p.verb in MUTATING or (p.verb == "move" and mouse_held)):
            return True
        if isinstance(p, Command) and p.verb in ("done", "say") and parser.buffer.strip()[-1] not in "\"'”’":
            return True
        if not timing.may_resend and (rejected or isinstance(p, Rejected)):
            return True
    return False


class FrameSource(Protocol):
    def latest(self, n: int = 1) -> list[Frame]: ...
    def newest(self) -> Frame | None: ...
    async def wait_first(self, timeout: float = 5) -> Frame | None: ...
    async def wait_change_after(self, t: float, timeout: float, client_t: float | None = None) -> Frame | None: ...
    async def wait_for(self, predicate, timeout: float, poll: float | None = None) -> Frame | None: ...


class CommandSink(Protocol):
    held: HeldState
    killswitch: KillSwitch

    async def execute(self, cmd: Command, frame: Frame | None) -> ExecResult: ...
    def release_all(self) -> list[OSEvent]: ...


def _stream_with_effort(provider, messages, images, max_tokens, effort, *, tools=None):
    """provider.stream honoring per-call reasoning effort and native planner tools.

    Signature-checked so existing providers (and test fakes) keep working
    unchanged; only adapters accepting `reasoning_effort` receive it."""
    import inspect

    try:
        params = inspect.signature(provider.stream).parameters
    except (TypeError, ValueError):
        params = {}
    kw: dict[str, Any] = {"images": images, "max_tokens": max_tokens}
    if tools is not None:
        kw["tools"] = tools
    if effort and "reasoning_effort" in params:
        kw["reasoning_effort"] = effort
    return provider.stream(messages, **kw)


class Brain:
    # A mutating line, or a line a `point` returns, that is denied, declined
    # or fails stops the run (public #296): the lines after it were planned
    # on it having run, and a failed `open` would leave queued typing aimed
    # at the previous app. The server's brain stops or recovers on each line
    # in its own _dispatch.
    stops_on_refused_line = True

    def __init__(
        self,
        *,
        provider: Provider,
        escalation_provider: Provider | None = None,
        decider: Decider | None,
        ring: FrameSource,
        executor: CommandSink,
        gate: SafetyGate,
        clock: SessionClock,
        telemetry: Telemetry | None = None,
        tasks: TaskStore | None = None,
        killswitch: KillSwitch | None = None,
        config: BrainConfig | None = None,
        printer: Printer | Callable[[str], None] | None = None,
        cursor: Callable[[], tuple[float, float]] | None = None,
        ax_chain: Callable[[float, float], list] | None = None,
        user_idle: Callable[[], float] | None = None,
        pointer=None,
        elements=None,
        app_notes=None,
        front_app: FrontApp | None = None,
        frames_held: Callable[[], tuple[str, float] | None] | None = None,
        frame_ready: Callable[[Frame], bool] | None = None,
        focus_reader: Callable[[], dict | None] | None = None,
    ):
        self.provider = provider
        self.escalation_provider = escalation_provider
        if escalation_provider is provider:
            raise ValueError("Escalation needs a separate provider instance")
        if escalation_provider is not None and hasattr(escalation_provider, "set_cache_key"):
            session_seed = getattr(telemetry, "session_id", None)
            if session_seed:
                escalation_provider.set_cache_key(f"{session_seed}:escalate")
        self._route_escalate_reason: str = ""
        self._batch: bool = False
        self._batch_stop: bool = False
        self._turn_unrun: bool = False
        self._verified_action: bool = False
        self._named_waiting: bool = False
        self._named_lines: set[int] = set()
        self._sent: list[tuple[int, tuple[str, str, str]]] = []
        self.typed_task: bool = False
        self._confirmed_named: dict[int, str] = {}
        self._row_redraw: RowRedraw | None = None
        self._frame_before_send: Frame | None = None
        self._view_moved: bool = False
        self._table_before_move: str | None = None
        self._planned_page: tuple[str | None, frozenset[str]] | None = None
        self._return_t: float | None = None
        self._focus_reader = focus_reader
        # (reason, brain time the hold was reported) while the client holds
        # screen frames, else None (server/session.py). No turn plans on, and
        # no done is judged from, a frame that arrived before the hold.
        self.frames_held = frames_held
        self.frame_ready = frame_ready or (lambda _frame: True)
        self._verify_held: str | None = None  # why the last done check was not judged
        # Reads and activates the frontmost app (act/focus.py); the CLI sets
        # it in live mode. None: keyboard lines are never refocused.
        self.front_app = front_app
        # Issue #236. When a terminal confirmation opens, the app in front
        # (the target) is recorded; when it closes, the app the user answered
        # in. An approved click after it records the app it brought forward
        # (`_retarget`). Until a keyboard line has been refocused,
        # `_refocus_due` is set.
        self._refocus_due = False
        self._refocus_target: FrontTarget | None = None
        self._answered_in: FrontTarget | None = None
        # The target this line was refocused to; re-read right before the send.
        self._send_to: FrontTarget | None = None
        # An approved click left the app the user answered in (the terminal)
        # in front for the whole retarget wait: the app it brings, if any,
        # is not known yet. The next keyboard line adopts an app that is
        # neither the old target nor the terminal, else it is refused.
        self._target_pending = False
        # The user's per-app notes (app_notes.AppNotes); None = none sent.
        self.app_notes = app_notes
        # Pointer lane for `point "..."` lines; None = not available here.
        self.pointer = pointer
        # Accessibility element tables from the client (elements.ElementStore);
        # None = no tables here, coordinates only.
        self.elements = elements
        self.table = None  # the table shown to the model this turn
        # Where the pointer and keyboard focus will be once the lines assessed
        # so far have run (safety gate targets, `_plan`), and where the
        # held mouse button went down.
        self._pointer_at: tuple[int, int] | None = None
        self._focus: dict | None = None  # planned keyboard focus, None = unknown
        self._focus_from_client = False  # True when _focus was carried from client_focus for this turn only
        self._focus_carried_app: str | None = None  # frontmost app when carried focus was captured
        self._focus_not_run_gen = 0  # incremented when a focus-moving line does not run
        self._carried_plans: dict[int, tuple[int, dict, str | None]] = {}  # id(cmd) -> (gen, el, app)
        self._local_focus_plans: dict[int, tuple[tuple[int, int, int] | None, dict]] = {}
        self._client_stale = False  # a line planned this turn moves focus: the client's report is old
        self._planned_held: set[str] = set()  # keys held once the planned lines have run
        self._hold_points: dict[int, tuple[int, int] | None] = {}  # id(hold mouse line) -> where it presses
        self._held_at: tuple[int, int] | None = None  # where the held mouse button went down
        self._focus_moved_t = 0.0  # monotonic time the last focus-moving line ran
        self._releasing = False  # letting go of a held mouse button as a run ends: the stop checks let it through
        self._moving_back = False  # the let-go move back is out and has not finished
        self.decider = decider
        self.ring = ring
        self.space = coordinate_space(provider, (config or BrainConfig()).coordinate_space)
        self.executor = executor
        self.gate = gate
        self.clock = clock
        self.telemetry = telemetry
        if hasattr(self.provider, "set_cache_key"):
            session_seed = getattr(telemetry, "session_id", None)
            if session_seed:
                self.provider.set_cache_key(session_seed)
        self.tasks = tasks or TaskStore()
        self.note_task_id: int | None = None  # the CLI shares its database with other processes
        self.killswitch = killswitch or executor.killswitch
        self.cfg = config or BrainConfig()
        self.print = printer or Printer(clock)
        self.cursor = cursor
        self.ax_chain = ax_chain
        self.user_idle = user_idle
        self.confirmed: list[str] = []
        self.feedback: list[str] = []
        self.transcript: list[str] = []
        self.hints: list[str] = []
        # Hints that go to the model but stay out of run logs (the user's memory).
        self.private_hints: list[str] = []
        self.timings: list[ActionTiming] = []
        self.extra_images: list[Frame] = []
        self.interrupted = asyncio.Event()
        # Why each pending interrupt was raised, in order: a user takeover, the
        # brain's own stale-plan replan (`_replan_watch`) and a line the client
        # rejected (server/dispatch.py) are recovered differently.
        self._interrupt_reasons: list[str] = []
        # A terminal confirmation is open, and when the last one opened and
        # closed (time.monotonic): see ANSWER_KEY and _answers_prompt.
        self._answering = False
        self._asked_t = float("inf")
        self._answered_t = float("-inf")
        # User takeovers that were not ignored: the CLI stops a type line
        # when this changes while it types (Executor.user_event_count).
        self.takeovers = 0
        self.task_from_partial = False
        self._done_summary: str | None = None
        self._last_dispatch_t: float | None = None
        self._last_dispatch_client_t: float | None = None  # the client's own clock (ack `at`)
        self._last_posted_client_t: float | None = None  # same, for _last_mutating_cmd only
        self._last_posted_t: float | None = None  # session post time for _last_mutating_cmd
        self._last_mutating_cmd: Command | None = None
        self._held_at_mutation: frozenset[str] = frozenset()  # keys held down when that command ran (#1723)
        self._changes_at_mutation: int | None = None  # the ring's change count before that command
        self._seq_at_mutation: int | None = None  # the ring's newest frame seq before that command
        self._table_at_mutation: tuple[dict[int, dict], int, int] | None = None  # elements and size before it
        self._watchers: list[asyncio.Task] = []  # app-response clocks, outlive their turn
        self._hold: asyncio.Event | None = None  # set = the next turn's commands may run
        self._turn_mutated = False
        self._ever_mutated = False
        self._action_acknowledged = False
        self._blip_sleep = asyncio.sleep
        self._answered = False
        self._model_failed = False  # the last turn ended because the model call failed
        self._turn_commands = 0  # command lines of the current turn handed to the dispatcher
        self.last_point = None  # PointResult of the last `point` line
        self._inspected = False  # guide: this turn asked to inspect, so another turn follows
        self._showed = False  # guide: this turn had a line that was not refused
        self._refused_turn = False  # background: a global shortcut was refused, skip the rest of the turn
        # Mouse drawing this turn (commands.MAX_STROKES_PER_TURN, MAX_STROKE_POINTS):
        # strokes started, move points in the stroke held now, and whether a
        # line went past a limit (the rest of the turn is skipped).
        self._turn_strokes = 0
        self._stroke_points = 0
        self._stroke_capped = False
        self._opened: str | None = None  # name of the last `open "..."` that ran
        self.said: list[str] = []  # say lines, in order (guide answers, follow-up context)
        # Verbs this turn ran (refused and denied lines included): a turn of
        # only say (and note/task) lines is a question to the user.
        self._turn_verbs: set[str] = set()
        self.draw_budget = draw.DrawBudget()
        # Repeated-step guard: the action lines of this turn and of the last
        # turn that acted, their canonical keys (normalizing app aliases), and
        # how many turns in a row repeated them.
        self._turn_actions: list[str] = []
        self._turn_points: list[tuple[float, float] | None] = []  # where each action landed, None: unknown
        # Frames kept during this turn, from the newest when it began, for the
        # repeat check; the last one looked at, and whether any were missed (#2607).
        self._turn_frames: list[Frame] = []
        self._turn_anchor: Frame | None = None
        self._turn_gap = False
        self._turn_acted = 0  # index in _turn_frames of the first frame after the turn's first action
        # (newest when a turn began, newest at its first action) of recent
        # turns: what changed there changed while nothing of ours was sent.
        self._quiet_looks: list[tuple[Frame, Frame]] = []
        self._prev_actions: list[str] = []
        self._turn_keys: list[str] = []
        self._prev_keys: list[str] = []
        self._turn_action_labels: list[str] = []
        self._action_history: list[list[str]] = []
        self._action_labels: list[list[str]] = []
        self._osc_anchors: tuple[list[str], list[str]] | None = None
        self._osc_streak = 0
        self._cycle3_anchors: tuple[list[str], list[str], list[str]] | None = None
        self._cycle3_streak = 0
        self._turn_opened: set[str] = set()
        self._task_opened: set[str] = set()
        self._repeat_streak = 0
        # Repeated-inspect guard (#2230): the last inspected box, a thumbnail of
        # what it showed, and how many times in a row it came back unchanged.
        self._last_inspect: tuple[tuple, bytes] | None = None
        self._inspect_streak = 0
        self._early_done_failed = False
        self.replans_skipped = 0  # stale-plan checks the element table answered without a frame upload
        # Areas (changed_rect) that changed on their own during this task, not
        # right after an action: a video, a ticker, an animated ad.
        self._changing_areas: list[list[int]] = []
        self._repeat_blocked: list[str] = []  # display lines for the stuck result
        # Lightweight within-task multi-turn text history and pre-action visual/state baseline.
        self._turn_history: list[tuple[str, str]] = []
        self._prev_turn_frame: Frame | None = None
        self._prev_turn_cmds: list[str] = []
        self._prev_turn_click_pts: list[tuple[int, int]] = []
        self._prev_turn_mutated = False
        self._prev_state: TurnStateSnapshot | None = None
        self._turn_emitted: list[str] = []
        self._turn_emitted_redacted: list[str] = []
        self._turn_ran: list[str] = []
        self._turn_click_pts: list[tuple[int, int]] = []
        # Append-only KV-cache rolling memory, privacy-safe in-memory recall, and System 2 reflector.
        self._memory = RollingMemory("", max_tokens=self.cfg.memory_max_tokens)
        self._recall_store = InMemoryRecallStore()
        self._reflector = PostActionReflector(
            self.provider,
            effort=self.cfg.reflect_effort,
            max_tokens=self.cfg.reflect_max_tokens,
            rescue_on_empty=self.cfg.reasoning_rescue,
        )
        self._server_len_checked = False
        self._prompt_elements_enabled: bool | None = None
        self._active_plan: str = ""
        self._escalate_reason: str | None = None
        self._burst_turns: int = 0
        self._burst_actions: list[str] = []
        self._post_frame_fresh: bool = True
        self._post_think_frames: list[Frame] = []
        self._stuck_reflect_count: int = 0
        self._consecutive_escalates: int = 0
        # Act-or-wait dynamic settle (brain/settle.py).
        self.wait_judge: settle.WaitJudge = settle.LocalJudge()
        self.last_wait: settle.StepWait | None = None
        self.other_acting: Callable[[], bool] = lambda: False
        self._lines_after: Callable[[], list[Command] | None] = lambda: None
        self._step_start_t: float = 0.0
        self._early_wait: str | None = None
        self._early_wait_frame: Frame | None = None
        self._early_answers: list = []
        self._turn_no: int = 0
        self._turn_request_t: float | None = None
        # Stuck-run recovery (brain/recover.py).
        self._recover = recover.Recover(background=self.cfg.background)
        self._turn_recover_keys: list[tuple[str, str]] = []
        self._turn_not_run: set[str] = set()
        self._turn_refused: dict[str, str] = {}
        self._turn_recover_skips: int = 0
        self._table0: tuple | None = None
        # False-done verification (done_proof, done_state, done_recheck, table_proof).
        self._results_refusals: int = 0
        self._done_state_refusals: int = 0
        self._start_url: str | None = None
        self._refused_why: str | None = None
        self._done_sent_back: bool = False
        self._sent_back_why: str | None = None
        self._play_state_at_send_back: bool = False
        self._ad_sent_back: bool = False
        self._ad_holds: int = 0
        self._answer_said: bool = False
        self._said0: int = 0
        self._confirmation_refused: bool = False
        self._ran_action: bool = False
        self._no_effect: str | None = None
        self._no_effect_changes: int | None = None
        self._no_effect_refusals: int = 0
        self._input_seq: int | None = None
        self._input_client_t: float | None = None
        self._run_seq0: int | None = None

    # ------------------------------------------------------------------ utils
    def _log(self, type_: str, **fields) -> None:
        if self.telemetry:
            self.telemetry.event(type_, **fields)

    def _answers_prompt(self, keycode: int | None, at: float) -> bool:
        """Was a key pressed at `at` (time.monotonic, on the monitor's
        thread) part of the answer to a terminal confirmation? The loop may
        handle the key's callback long after it was pressed (it is busy
        posting a typed chunk), so the window is judged by when the key was
        pressed, never by when the loop got to it."""
        if at < self._asked_t:
            # Pressed before the last prompt opened, even when the loop
            # handles it only while that prompt is open: a takeover.
            return False
        if self._answering:
            return True
        # Any key pressed while the prompt was open, or a Return or keypad
        # Enter that came up to ANSWER_GRACE_S after it closed (also one that
        # reads the same time as the close on a 15.6 ms Windows clock). Any
        # other key at or after the close is a takeover.
        return at < self._answered_t or (keycode in RETURN_KEYCODES and at - self._answered_t < ANSWER_GRACE_S)

    def interrupt(self, reason: str = "user input", keycode: int | None = None, at: float | None = None) -> None:
        """Called from the input monitor (on the loop) when the user takes
        over. `at`: time.monotonic when the key was pressed (None: now)."""
        if reason == ANSWER_KEY and self._answers_prompt(keycode, time.monotonic() if at is None else at):
            # The user is typing the answer to a terminal confirmation (y,
            # Return), or its Return arrived late: not a takeover. The kill
            # switch (Esc twice) and a mouse takeover still stop the line.
            self._log("interrupt_ignored", reason=reason)
            return
        if reason.startswith("user"):
            self.takeovers += 1
            if self._target_pending:
                # Issue #236: after the user takes over, the app a pending
                # click may bring is never adopted, and the old target is not
                # typed into either: no target until the next prompt records
                # one, so a keyboard line before it is refused (log only).
                self._target_pending = False
                self._refocus_target = None
                self._log("refocus", line="", result="pending_cleared", reason=reason)
        if not self.interrupted.is_set():
            self._interrupt_reasons = []  # a fresh interrupt: only its own reasons count
        self._interrupt_reasons.append(reason)
        del self._interrupt_reasons[:-8]  # only the reasons still pending are read
        self.interrupted.set()
        self._log("interrupt", reason=reason)

    def add_utterance(self, text: str) -> None:
        """Final transcript. If the task started from a partial, upgrade it."""
        self.transcript.append(text)
        if self.task_from_partial and getattr(self, "task", None):
            self.task_from_partial = False
            if text.strip() != self.task.strip():
                self.feedback.append(f"The user finished speaking; full request: {text!r}")
                self.task = text

    def _cursor_px(self, frame: Frame) -> tuple[int, int] | None:
        if not self.cursor or frame.display is None:
            return None
        try:
            gx, gy = self.cursor()
        except Exception:
            return None
        return Mapping.for_frame(frame).to_shot(gx, gy)

    async def _decide_checked(
        self, questions, *, text: str, images=(), timeout_s: float | None = None
    ) -> tuple[list | None, bool]:
        """Run the decider and return `(answers, failed)` without shared state so
        concurrent `_early_done` and `_replan_watch` calls never clobber each other."""
        if self.decider is None:
            return None, False
        if timeout_s is None:
            timeout_s = DECIDE_TIMEOUT_S
        t0 = time.perf_counter()
        try:
            # asyncio.timeout, not wait_for: on Python 3.11 wait_for drops a
            # cancel that lands as the answer arrives (tests/test_no_wait_for.py).
            async with asyncio.timeout(timeout_s):
                answers = await self.decider.decide(questions, text=text, images=list(images))
        except Exception as exc:
            self.print(f"decide {','.join(q.name for q in questions)} failed: {type(exc).__name__}: {str(exc)[:120]}")
            self._log("decision_error", questions=[q.name for q in questions], error=str(exc)[:300])
            table_proof.decision_failed(self)
            return None, True
        ms = (time.perf_counter() - t0) * 1000
        self._log(
            "decision",
            backend=getattr(self.decider, "name", ""),
            ms=round(ms, 1),
            answers=[{k: v for k, v in a.__dict__.items() if v is not None} for a in answers],
        )
        return answers, False

    async def _decide(self, questions, *, text: str, images=(), timeout_s: float = 8.0) -> list | None:
        answers, _ = await self._decide_checked(questions, text=text, images=images, timeout_s=timeout_s)
        return answers

    # --------------------------------------------------------------- grounding
    async def ground_target(self, utterance: str, frame: Frame) -> None:
        """Resolve 'this/that' to an AX element near the cursor via `target`."""
        if not DEICTIC.search(utterance) or not self.ax_chain or not self.cursor or frame.display is None:
            return
        try:
            gx, gy = self.cursor()
            chain = self.ax_chain(gx, gy)
        except Exception:
            return
        labels, seen = [], set()
        for el in chain:
            lbl = el.label()
            if lbl not in seen:
                seen.add(lbl)
                labels.append((lbl, el))
        if len(labels) < 2:
            if labels:
                self.hints.append(f"Element under the cursor: {labels[0][0]}")
            return
        answers = await self._decide(
            [dq.target([l for l, _ in labels])], text=f"User said: {utterance}", images=[frame]
        )
        if not answers or answers[0].choice is None:
            return
        el = dict(labels)[answers[0].choice]
        m = Mapping.for_frame(frame)
        center = m.to_shot(el.x + el.w / 2, el.y + el.h / 2) if el.w else None
        if center and self.space == NORM1000:
            center = (round(center[0] * 1000 / frame.width), round(center[1] * 1000 / frame.height))
        where = f" at {center[0]} {center[1]}" if center else ""
        self.hints.append(f"User most likely means: {answers[0].choice}{where}")
        self.print(f"target -> {answers[0].choice}{where}")

    # ---------------------------------------------------------------- dispatch
    def _lets_go(self, cmd: Command) -> bool:
        """True for a release of held input: after a refusal skips the rest of
        a turn, letting go still runs (as `_stroke_limit`), so a held key or
        button before the refused line is not left down."""
        return cmd.verb == "release" and (
            cmd.args.get("key") != "mouse" or self._held_at is not None or self.gate.mouse_held()
        )

    def refuses(self, cmd: Command) -> bool:
        """Guide mode never acts: True for every line it does not allow.
        Background and Private Drive: True for system shortcuts (and in Private
        Drive, screenshot chords) — including chords formed with held keys —
        and the rest of their turn.
        After a refusal skips the rest of a turn, a release line still runs:
        letting go of held input always does (as `_stroke_limit`), so a
        `hold shift` before the refused line is not left down."""
        if self._refused_turn and not self.cfg.guide and self._lets_go(cmd):
            return False
        if self._refused_turn and not self._releasing and not self.cfg.guide:
            return True
        held = self.gate.held_keys()
        if (
            self.cfg.background
            and not self._releasing
            and (self._refused_turn or global_shortcut(cmd, self.cfg.platform, held=held))
        ):
            return True
        if (
            self.cfg.private_drive
            and not self._releasing
            and (self._refused_turn or private_drive_shortcut(cmd, self.cfg.platform, held=held))
        ):
            return True
        return self.cfg.guide and cmd.verb not in GUIDE_VERBS

    def _line_key(self, cmd: Command) -> str:
        return recover.line_key(cmd.verb, cmd.as_written, cmd.args.get("keys") if cmd.verb == "press" else None)

    def _table_now(self) -> dict[int, dict] | None:
        t = getattr(self.elements, "latest", None) if self.elements is not None else None
        return dict(t.elements) if isinstance(getattr(t, "elements", None), dict) else None

    def _table_moved(self) -> bool:
        """The client's element table changed since this turn started."""
        return self._table0 != self._table_now()

    def carry_sends(self, earlier: "Brain") -> None:
        """Carry prior sends from an earlier task in a task list."""
        self._sent = [(0, key) for _, key in earlier._sent] + self._sent

    def _resend_verdict(self, cmd: Command, v: Verdict, sends: tuple[str, str, str] | None) -> Verdict:
        """A send asks the user first, even with confirmations off, when an
        earlier turn already sent (public #95), or when the same send to the
        same target already ran in this task."""
        if sends is None or v.action == "deny":
            return v
        earlier = [t for t, _ in self._sent if t < self._turn_no]
        same = [t for t, key in self._sent if key == sends]
        if not earlier and not same:
            return v
        if same:
            reason = f"sends again: the same message to the same place was already sent in turn {same[0]}"
        else:
            reason = f"sends again: a message was already sent in turn {earlier[0]} of this task"
        self.print(f"  {cmd.raw}: {reason}, asking")
        if v.force:
            return replace(v, action="confirm", reason=f"{v.reason}; {reason}")
        return Verdict("confirm", reason, v.risk, v.decision_ms, v.backend, force=True)

    def _not_run(self, cmd: Command) -> None:
        """A line that did not run (refused, skipped, denied or failed) was
        planned at stream time as if it would: drop the focus it planned."""
        self._turn_not_run.add(self._line_key(cmd))
        self._carried_plans.pop(id(cmd), None)
        if moves_focus(cmd):
            self._focus = None
            self._focus_from_client = False
            self._focus_carried_app = None
            self._focus_not_run_gen += 1

    def _refuse(self, cmd: Command, timing: ActionTiming, assessment: asyncio.Task | None) -> None:
        self._not_run(cmd)
        if assessment is not None:
            assessment.cancel()
        timing.dispatched_t = self.clock.now()
        timing.extra["verdict"] = "deny"
        if not self.cfg.guide:
            # Background: never a `done` from a turn whose plan could not run.
            if self._refused_turn:
                self.confirmed.append(f"{cmd.as_written} (skipped: an earlier line was refused)")
            else:
                self._refused_turn = True
                if self.cfg.private_drive:
                    self.confirmed.append(f"{cmd.as_written} (refused: private mode)")
                    if resolve_platform(self.cfg.platform) == "macos":
                        why = (
                            "in Private mode keys go only to the shared app, so system shortcuts (app search, "
                            "the app switcher) and screenshots do nothing"
                        )
                    else:
                        why = "in Private mode system shortcuts and screenshots are not sent"
                    self.feedback.append(
                        f"{cmd.as_written} refused: {why}. Work inside the shared app. "
                        "The rest of that turn was skipped."
                    )
                    self.print(f"  REFUSED {cmd.raw}: private mode")
                    self._log("private_refused", line=cmd.raw)
                    self._finish_timing(timing)
                    return
                self.confirmed.append(f"{cmd.as_written} (refused: background mode)")
                can_open = self.cfg.app_client and resolve_platform(self.cfg.platform) in ("macos", "windows")
                how = (
                    'To launch or switch to an app write open "App Name".'
                    if can_open
                    else "Work inside the app you are given, or click inside one of its windows."
                )
                self.feedback.append(
                    f"{cmd.as_written} refused: in Background mode keys reach only the app in front, so system "
                    f"shortcuts (app search, the app switcher) do nothing. {how} The rest of that turn was skipped."
                )
                self.print(f"  REFUSED {cmd.raw}: background mode")
                self._log("background_refused", line=cmd.raw)
            self._finish_timing(timing)
            return
        self.confirmed.append(f"{cmd.as_written} (refused: guide mode never acts)")
        self.feedback.append(
            f"{cmd.as_written} refused: Guide mode never acts. Show it with point, circle or arrow "
            "and let the user do it."
        )
        self.print(f"  REFUSED {cmd.raw}: guide mode")
        self._log("guide_refused", line=cmd.raw)
        self._finish_timing(timing)

    def refuses_draw(self, cmd: Command, timing: ActionTiming, assessment: asyncio.Task | None) -> bool:
        """Check a draw line once (capability and limits). True: refused here,
        with feedback for the model; the run goes on (a drawing is not an action)."""
        if cmd.verb not in draw.ALL_DRAW_VERBS:
            return False
        timing.extra["draw_checked"] = True
        why = self._draw_refusal(cmd)
        if why is None:
            return False
        if assessment is not None:
            assessment.cancel()
        timing.dispatched_t = self.clock.now()
        timing.extra["verdict"] = "deny"
        timing.extra["soft"] = True
        self.confirmed.append(f"{cmd.as_written} (not drawn: {why})")
        self.feedback.append(f"{cmd.as_written} not drawn: {why}")
        self.print(f"  NOT DRAWN {cmd.raw}: {why}")
        self._log("draw_refused", line=cmd.raw, reason=why)
        self._finish_timing(timing)
        return True

    def skips_past_stroke_limit(self, cmd: Command, timing: ActionTiming, assessment: asyncio.Task | None) -> bool:
        """Count a line against this turn's mouse-drawing limits, once, in
        command order. True: it went past a limit, or an earlier line did, so
        it is skipped. A drawing is otherwise bounded only by the model's
        reply, and the prompt's limit is only text. Not a denial: the run goes
        on, and the model finishes the drawing on the next turn."""
        timing.extra["stroke_checked"] = True
        why = self._stroke_limit(cmd)
        if why is None:
            return False
        first = not self._stroke_capped
        self._stroke_capped = True
        self._not_run(cmd)
        if assessment is not None:
            assessment.cancel()
        if cmd.verb == "hold" and cmd.args.get("key") == "mouse":
            self._hold_points.pop(id(cmd), None)
            self._planned_held.discard("mouse")  # the button never goes down
        timing.dispatched_t = self.clock.now()
        timing.extra["verdict"] = "deny"
        timing.extra["soft"] = True
        timing.extra["stroke_limit"] = True
        self.confirmed.append(f"{cmd.as_written} (skipped: {why})")
        if first:
            self.feedback.append(
                f"{cmd.as_written} and the rest of that turn were skipped: {why}. One turn draws at most "
                f"{MAX_STROKES_PER_TURN} strokes and {MAX_STROKE_POINTS} move points in one stroke; "
                "look at the new screenshot and draw the rest now."
            )
            self.print(f"  SKIPPED {cmd.raw}: {why}")
            self._log("stroke_limit", line=cmd.raw, reason=why)
        self._finish_timing(timing)
        return True

    def _stroke_limit(self, cmd: Command) -> str | None:
        """Why a line may not run under this turn's drawing limits, or None.
        Counts strokes (`drag`, `hold mouse`) and moves while the button is
        held. Once a line went past, every later line of the turn is skipped,
        except a release: letting go of what is held always runs."""
        held = self._held_at is not None or self.gate.mouse_held()
        if self._stroke_capped:
            if cmd.verb == "release" and (cmd.args.get("key") != "mouse" or held):
                return None
            return "an earlier line went past the drawing limit"
        if cmd.verb == "drag" or (cmd.verb == "hold" and cmd.args.get("key") == "mouse"):
            if self._turn_strokes >= MAX_STROKES_PER_TURN:
                return f"more than {MAX_STROKES_PER_TURN} strokes in one turn"
            self._turn_strokes += 1
            if cmd.verb == "hold":
                self._stroke_points = 0
        elif cmd.verb == "move" and held:
            if self._stroke_points >= MAX_STROKE_POINTS:
                return f"more than {MAX_STROKE_POINTS} move points in one stroke"
            self._stroke_points += 1
        return None

    def _draw_refusal(self, cmd: Command) -> str | None:
        """Why a draw line may not go out (capability, limits), or None."""
        if not self.cfg.draw and not draw.is_legacy(cmd):
            return (
                "this client cannot draw that; use say, point, or plain circle, arrow and highlight "
                "lines without labels, ids or options"
            )
        return self.draw_budget.check(cmd, self.clock.now())

    def draw_event(self, kind: str, ids: list[str] | None = None, by: str = "user") -> None:
        """The client reported something about the drawings (`draw.event`)."""
        if kind == "cleared":
            self.draw_budget.cleared()
        elif kind == "dismissed":
            self.draw_budget.dismissed(ids or [])
        line = draw.feedback_line(kind, ids, by)
        # The same news twice tells the model nothing new (a drawing that
        # settled twice, a repeated pause): keep the first copy.
        if line not in self.feedback:
            self.feedback.append(line)

    def _hit(self, x: int, y: int) -> dict | None:
        """The smallest element of this turn's table under a point, or None."""
        table = self.table
        if table is None:
            return None
        hits = [
            (el["w"] * el["h"], n, el)
            for n, el in table.elements.items()
            if el["x"] <= x < el["x"] + el["w"] and el["y"] <= y < el["y"] + el["h"]
        ]
        return min(hits, key=lambda h: (h[0], h[1]))[2] if hits else None

    def _under(self, cmd: Command) -> str:
        """For a pixel click, the smallest element of this turn's table under
        the point (`button "Delete selected"`); "" when there is no table, no
        element there, or the command is not a click."""
        if cmd.verb not in ("click", "double") or "x" not in cmd.args:
            return ""
        el = self._hit(cmd.args["x"], cmd.args["y"])
        return element_describe(el) if el else ""

    def _read_local_focus_snapshot(self) -> tuple[tuple[int, int, int] | None, dict] | None:
        """Read the local focus probe once and normalize it to `(identity, element)`.

        Supports both `WinFocusSnapshot` (carrying `(fg_hwnd, focus_hwnd, pid)`)
        and plain element dicts used by offline tests.
        """
        if self._focus_reader is None:
            return None
        try:
            raw = self._focus_reader()
        except Exception:
            return None
        if raw is None:
            return None
        if isinstance(raw, dict):
            return (None, dict(raw))
        el = getattr(raw, "element", None)
        ident = getattr(raw, "identity", None)
        if isinstance(el, dict):
            return (ident, dict(el))
        return None

    def client_focus(self) -> dict | None:
        """The element with keyboard focus as the client last reported it
        (client.state `ax_focus`), or from a local focus probe (Windows CLI)."""
        snap = self._read_local_focus_snapshot()
        return snap[1] if snap is not None else None

    def _focus_app(self) -> str | None:
        """The client's currently reported frontmost app name, or None."""
        return None

    def _carried_focus_override(self, carried_el: dict, carried_app: str | None) -> list[dict] | None:
        """Return replacement `targets` if the client's current focus moved
        away from a carried address/search bar since `_plan`, else None."""
        if carried_app is not None and self._focus_app() != carried_app:
            return []
        cf = self.client_focus()
        if cf is not None and cf != carried_el:
            return [cf]
        return None

    def _note_focus_moved(self) -> None:
        """A line that may have moved keyboard focus just ran: older focus
        reports from the client no longer count."""
        self._focus_moved_t = time.monotonic()

    def _focused(self) -> list[dict]:
        """What Space or Return would press: the brain's planned focus and,
        unless a line planned since may have moved focus, the client's report
        when it is newer than the last line that did. Both are checked: a
        fresh report of button "Delete selected" asks even when an earlier
        turn planned focus on a text field. [] when neither can be named
        (the gate then asks)."""
        out = [self._focus] if self._focus is not None else []
        if not self._client_stale and (f := self.client_focus()):
            out.append(f)
        return out

    def _plan(self, cmd: Command) -> dict:
        """What the safety gate needs about where a line lands, as
        `gate.assess` keywords. Call once per command in command order: it
        also advances the planned pointer, keyboard focus and held keys,
        which streamed lines are assessed against before the earlier lines
        have run.

        targets:
        - click / double: the element under the point; drag: under the drop.
        - hold mouse / release mouse: the element under the pointer (the last
          point a line moved it to), since a button fires where it is
          released.
        - press or hold of Space or Return, and typing a space or line break:
          the focused element (`_focused`).
        held: keys a `hold` line before this one keeps down, so `hold cmd`
        then `press return` is checked as Cmd+Return."""
        v, a = cmd.verb, cmd.args
        held = frozenset(self._planned_held)
        out: list[dict | None] = []
        used_carried_focus = False
        local_snap: tuple[tuple[int, int, int] | None, dict] | None = None
        local_read = False
        focus_key = (v == "press" and bool(set(a["keys"]) & FOCUS_KEYS)) or (v == "hold" and a.get("key") in FOCUS_KEYS)
        pressing_return = (v == "press" and "return" in a["keys"]) or (v == "hold" and a.get("key") == "return")
        if v in ("click", "double") and "x" in a:
            out.append(self._hit(a["x"], a["y"]))
        elif v == "drag":
            out.append(self._hit(a["x2"], a["y2"]))
        elif (
            v in ("hold", "release")
            and (a.get("key") == "mouse" or (a.get("key") == "all" and "mouse" in self._planned_held))
            and self._pointer_at is not None
        ):
            out.append(self._hit(*self._pointer_at))
        elif focus_key or v == "type":
            used_carried_focus = self._focus_from_client and self._focus is not None
            if self._focus_reader is not None:
                if self._focus is not None:
                    out.append(self._focus)
                if not self._client_stale:
                    local_read = True
                    local_snap = self._read_local_focus_snapshot()
                    if local_snap is not None:
                        _, local_el = local_snap
                        is_pw = local_el.get("role") == "password_field"
                        # Keep Return fail-closed everywhere for classic Win32 edit
                        # controls (e.g. Win+R Run dialog), while preserving
                        # password_field always-ask on every key.
                        if is_pw or not pressing_return:
                            out.append(local_el)
                            if not is_pw:
                                self._local_focus_plans[id(cmd)] = local_snap
            else:
                out += self._focused()
        targets = [e for e in out if e]
        if used_carried_focus and self._focus is not None:
            self._carried_plans[id(cmd)] = (self._focus_not_run_gen, self._focus, self._focus_carried_app)
        # Planned state after this line.
        if v in ("move", "click", "double", "scroll") and "x" in a:
            self._pointer_at = (a["x"], a["y"])
        elif v == "drag":
            self._pointer_at = (a["x2"], a["y2"])
        if v == "hold" and a.get("key") == "mouse":
            self._hold_points[id(cmd)] = self._pointer_at
            self._planned_held.add("mouse")
        elif v == "hold":
            self._planned_held.add(a["key"])
        elif v == "release" and a.get("key") == "all":
            self._planned_held.clear()
        elif v == "release":
            self._planned_held.discard(a["key"])
        if v == "wait" and self._focus_from_client:
            # Time passes during `wait`, so a popup or dialog can steal focus
            # before the next line runs: never carry client focus across `wait`.
            self._focus = None
            self._focus_from_client = False
            self._focus_carried_app = None
        if moves_focus(cmd):
            was_stale = self._client_stale
            self._client_stale = True
            if v in ("el_type", "type") and leaves_field_at(a["text"]) >= 0:
                # A typed Tab, backtab or Escape (any control character but a
                # line break) can move focus to a control the brain cannot
                # name: the next Space, Return or spaced text asks.
                self._focus = None
                self._focus_from_client = False
            elif v in ("el_focus", "el_type"):
                self._focus = a.get("element")
                self._focus_from_client = False
            elif v == "type":
                # Plain single-line typing without a shortcut modifier stays in
                # a verified search/address field for subsequent lines of the
                # same reply (public #2048); never carried across turns.
                if any(ch in LINE_BREAKS for ch in a["text"]) or bool(held - {"shift", "rightshift"}):
                    self._focus = None
                    self._focus_from_client = False
                elif (
                    self._focus is None
                    and not was_stale
                    and (
                        cf := (local_snap[1] if local_snap is not None else None) if local_read else self.client_focus()
                    )
                    is not None
                    and search_or_address_field(cf)
                    and not cf.get("dialog")
                ):
                    self._focus = cf
                    self._focus_from_client = True
                    self._focus_carried_app = self._focus_app()
            elif v in ("el_press", "click", "double") or focus_key:
                # A text field keeps focus once clicked; a button may open a
                # dialog whose default button takes it. Carried client focus
                # never outlives its turn, and Return in an address/search bar
                # submits or navigates away.
                el = a.get("element") if v == "el_press" else (targets[0] if targets else None)
                pressing_return = (v == "press" and "return" in a["keys"]) or (v == "hold" and a.get("key") == "return")
                if focus_key and self._focus_from_client:
                    if pressing_return or not (el and el.get("role") in TEXT_ROLES):
                        self._focus = None
                        self._focus_from_client = False
                    else:
                        self._focus = el
                else:
                    self._focus = el if el and el.get("role") in TEXT_ROLES else None
                    self._focus_from_client = False
            else:
                self._focus = None
                self._focus_from_client = False
        screen = list(self.table.elements.values()) if self.table is not None else []
        app = self._focus_app() or self.frontmost_app()
        request = getattr(self, "task", "") or ""
        return {
            "targets": targets,
            "held": held,
            "app": app,
            "screen": screen,
            "request": request,
            "focus": self._focused(),
        }

    def _planner_history(self, last: int = 12) -> list[str]:
        """The last `confirmed` lines as the planner prompt shows them."""
        start = max(0, len(self.confirmed) - last)
        return [self._confirmed_named.get(i, c) for i, c in enumerate(self.confirmed[start:], start)]

    def _note_confirmed(self, cmd: Command, status: str) -> None:
        self.confirmed.append(f"{cmd.as_written} ({status})")
        if what := element_text(cmd):
            self._confirmed_named[len(self.confirmed) - 1] = f"{element_report(cmd, what, status)} ({status})"

    def _amend_status(self, index: int, note: str) -> None:
        """Add `note` inside the closing parenthesis of `confirmed[index]` and its named copy."""
        if not 0 <= index < len(self.confirmed):
            return
        for book, key in ((self.confirmed, index), (self._confirmed_named, index)):
            line = book[key] if (book is self.confirmed or key in book) else None
            if isinstance(line, str) and line.endswith(")"):
                book[key] = line[:-1] + note + ")"

    def _note_row_click(self, cmd: Command, res: ExecResult) -> None:
        """After a click on a page's text row (`text_click: web`), have the next
        turn wait briefly for the row band to redraw."""
        el = cmd.args.get("element") if cmd.verb == "el_press" else None
        observed = res.observed if isinstance(res.observed, dict) else {}
        if not isinstance(el, dict) or observed.get("text_click") != "web":
            return
        try:
            x, y, w, h = (int(el[k]) for k in ("x", "y", "w", "h"))
        except (KeyError, TypeError, ValueError):
            return
        if w <= 0 or h <= 0:
            return
        ack_t = res.posted_t if res.posted_t is not None else self.clock.now()
        before = getattr(self, "_frame_before_send", None)
        self._row_redraw = RowRedraw((x, y, w, h), (x + w // 2, y + h // 2), before, ack_t, len(self.confirmed) - 1)

    async def _let_go_before_exit(self, why: str) -> None:
        """A run is ending (done, early done, max turns, timeout, an
        interrupt, an error or a cancel) with the mouse button still down.
        Letting go where the pointer is would fire the control under it: move
        back to where the button went down and let go there first, even after
        a stop. Best effort: if the move does not run, the button stays down."""
        if self._held_at is None:
            return
        frame = self.ring.newest()
        release = parse_line("release mouse")
        if frame is None or not isinstance(release, Command):
            return
        now = self.clock.now()
        timing = ActionTiming(0, 0, f"release mouse  [{why}]", frame.t, now, now, now, now)
        self._releasing = True
        try:
            await self._release_where_pressed(release, timing, frame)
        finally:
            self._releasing = False

    async def _let_go_bounded(self, why: str) -> None:
        """`_let_go_before_exit` within LET_GO_TIMEOUT_S, for a run or a
        batch that is ending on an error, a cancel or a closed connection.
        When the move back stalls (a slow client), the release still goes
        out after it: the client runs lines in order, so it lets go where the
        move left the pointer, not over the control the drag ended on."""
        try:
            async with asyncio.timeout(LET_GO_TIMEOUT_S):
                await self._let_go_before_exit(why)
        except BaseException:
            pass  # best effort; held input is released after this either way
        if self._moving_back:
            self._moving_back = False
            try:
                async with asyncio.timeout(1):
                    await self._release_after_stalled_move()
            except BaseException:
                pass

    async def _release_after_stalled_move(self) -> None:
        """Send `release mouse` without waiting for it to run. Commands run
        in this process here, so a move back cannot stall: nothing to do."""

    async def _release_held_keys(self, timing: ActionTiming, frame: Frame) -> None:
        """Release keyboard keys the agent holds after a refused shortcut ends
        the turn, so a split `hold cmd` + refused `press space` never leaves a
        modifier stuck down on the next turn. A held mouse button is left alone
        here (letting go blindly could click whatever is under the pointer)."""
        keys = sorted(self.gate.held - {"mouse"})
        if not keys:
            return
        self._releasing = True
        try:
            for key in keys:
                rel = parse_line(f"release {key}")
                if not isinstance(rel, Command):
                    continue
                done = asyncio.get_running_loop().create_future()
                done.set_result(Verdict("allow", "release held key after refused shortcut"))
                now = self.clock.now()
                t = ActionTiming(
                    timing.turn, timing.index, f"{rel.raw}  [refused shortcut]", timing.frame_t, now, now, now, now
                )
                await self._dispatch(rel, t, frame, done)
                self._planned_held.discard(key)
        finally:
            self._releasing = False

    async def _release_where_pressed(self, release: Command, timing: ActionTiming, frame: Frame) -> None:
        """A refused `release mouse` still leaves the button down, and letting
        go where the pointer is (Stop and Esc twice release every held
        button) would fire the control under it. Move back to where the
        button went down and let go there, only once the move ran: dragging
        off a control before letting go cancels it. Both lines skip the gate:
        they undo a press the gate allowed."""
        at, self._held_at = self._held_at, None
        if at is None:
            return
        back = parse_line(f"move {at[0]} {at[1]}", width=frame.width, height=frame.height)
        if not isinstance(back, Command):
            return
        self._pointer_at = at
        for c in (back, release):
            done = asyncio.get_running_loop().create_future()
            done.set_result(Verdict("allow", "release where pressed (the release was refused)"))
            now = self.clock.now()
            t = ActionTiming(
                timing.turn, timing.index, f"{c.raw}  [release where pressed]", timing.frame_t, now, now, now, now
            )
            self._moving_back = c is back  # stays set if the move stalls and is cancelled
            await self._dispatch(c, t, frame, done)
            self._moving_back = False
            ran = (
                self.timings
                and self.timings[-1] is t
                and t.extra.get("verdict") == "allow"
                and not t.extra.get("error")
            )
            if not ran:
                # Not let go here, where the drag got to: releasing held
                # input (the executor, or the client's own stop) takes the
                # button back to where it went down first.
                self.print(f"  {c.raw} did not run: held input is let go where the button went down")
                return

    def _snap(self, cmd: Command) -> Command:
        """`point X Y` on an element of this turn's table becomes `point #N`:
        the client then flies to the element's exact frame (re-read when it
        runs) instead of the model's pixel guess. The smallest element under
        the point wins; with none, the pixel point stays."""
        table = self.table
        if table is None or cmd.verb != "point_at":
            return cmd
        x, y = cmd.args["x"], cmd.args["y"]
        hits = [
            (el["w"] * el["h"], n, el)
            for n, el in table.elements.items()
            if el["x"] <= x < el["x"] + el["w"] and el["y"] <= y < el["y"] + el["h"]
        ]
        if not hits:
            return cmd
        _, n, el = min(hits, key=lambda h: (h[0], h[1]))
        label = cmd.args.get("label") or element_name(el)[:MAX_LABEL_CHARS]
        line = f"point #{n}" + (f" {quote(cmd.args['label'])}" if cmd.args.get("label") else "")
        return Command(
            "el_point",
            {"el": n, "element": el, "table": table.table, "label": label},
            line,
            cmd.index,
            source=cmd.as_written,
        )

    def _stopping(self) -> bool:
        """The kill switch or an interrupt is set, outside the move back and
        release that let go of a held mouse button (those run after a stop)."""
        return (self.killswitch.stopped or self.interrupted.is_set()) and not self._releasing

    def _skip_stopped(self, cmd: Command, timing: ActionTiming, held: set[str] | None = None) -> None:
        """The run stopped while this line waited for the gate (the decider,
        or the user's answer): it is not sent. Not a failure or a denial, so
        an interrupt stays an interrupt and does not become a stop. `held` is
        the gate's held keys before this line's finalize."""
        timing.dispatched_t = self.clock.now()
        timing.extra["skipped"] = "interrupted"
        if held is not None and held != self.gate.held:
            # finalize counted a hold (or a release) that never reached the OS.
            self.gate.held.clear()
            self.gate.held.update(held)
        if cmd.verb in MUTATING and self._turn_actions and self._turn_actions[-1] == cmd.as_written:
            self._turn_actions.pop()  # _repeats recorded a line that never ran
            if len(self._turn_keys) == len(self._turn_actions) + 1:
                self._turn_keys.pop()
            if len(self._turn_points) == len(self._turn_actions) + 1:
                self._turn_points.pop()
            if len(self._turn_action_labels) == len(self._turn_actions) + 1:
                self._turn_action_labels.pop()
        if cmd.verb in draw.ALL_DRAW_VERBS:
            self.draw_budget.release(cmd)
        if cmd.verb == "hold" and cmd.args.get("key") == "mouse":
            self._planned_held.discard("mouse")  # the button never went down
        self._not_run(cmd)
        self.confirmed.append(f"{cmd.as_written} (skipped: interrupted)")
        self.print(f"  SKIPPED {cmd.raw}: stopped before it was sent")
        self._log("stop_skipped", line=cmd.raw)
        self._finish_timing(timing)

    async def _finalize(self, cmd: Command, assessed: Verdict) -> Verdict:
        """gate.finalize. In the CLI the user answers a confirmation at the
        terminal, and the input monitor sees those keys: while the prompt is
        open they are the answer, not a takeover (`interrupt`)."""
        if self._batch and assessed.action == "confirm":
            self._batch_stop = True
        confirm = self.gate.confirm
        if confirm is None or self.cfg.app_client:
            return await self.gate.finalize(cmd, assessed)

        async def answered(c: Command, v: Verdict) -> bool:
            return await self._ask_terminal(confirm, c, v)

        self.gate.confirm = answered
        try:
            return await self.gate.finalize(cmd, assessed)
        finally:
            self.gate.confirm = confirm

    async def _ask_terminal(self, confirm, c: Command, v: Verdict) -> bool:
        """One terminal confirmation (the gate's, or `_ask_to_adopt`'s). While
        it is open the keys the user types are the answer, not a takeover."""
        self._answering = True
        self._asked_t = time.monotonic()
        try:
            if self.front_app is not None:
                # Every prompt records the app in front again (an approved
                # click may have brought another app forward since the
                # last one), unless that is the app the user answered the
                # last prompt in: then the terminal is still in front and
                # the target recorded before stays. Not readable: no
                # target, and the next keyboard line is refused.
                front = await asyncio.to_thread(read_front_target, self.front_app)
                if front is None or front != self._answered_in:
                    self._refocus_target = front
                    self._target_pending = False
            ok = await confirm(c, v)
        finally:
            self._answering = False
            self._answered_t = time.monotonic()
            if self.front_app is not None:
                self._refocus_due = True
                self._answered_in = None
        if self.front_app is not None:
            self._answered_in = await asyncio.to_thread(read_front_target, self.front_app)
        return ok

    async def _ask_to_adopt(self, cmd: Command, adopt_target: FrontTarget) -> str | None:
        """A click is pending and an app that is neither the old target nor
        the terminal is in front: it may be the app the click brought, or one
        that came forward on its own (a Gatekeeper or update dialog). Ask the
        user, through the terminal prompt, before typing into it. Returns None
        on a yes (the prompt re-recorded the target and the app answered in,
        as any prompt does), else the reason the line is refused: no terminal
        prompt here, an unreadable bundle id, a system agent on the floor list
        (`ADOPT_NEVER`, refused without asking), or a no."""
        confirm = self.gate.confirm
        if confirm is None or self.cfg.app_client or self.front_app is None:
            return "adopt_cannot_ask"
        pid = target_pid(adopt_target)
        bundle = await asyncio.to_thread(self.front_app.bundle_id, pid)
        if bundle is None:
            return "adopt_bundle_unknown"
        if bundle.lower() in ADOPT_NEVER:
            self._log("refocus", line=cmd.verb, result="adopt_never", bundle=bundle)
            return "adopt_never"
        name = await asyncio.to_thread(self.front_app.app_name, pid) or bundle
        verdict = Verdict("confirm", reason=f'the click brought "{name}" ({bundle}) forward; type into it?')
        self._log("refocus", line=cmd.verb, result="adopt_ask", bundle=bundle)
        # The prompt records the app in front when it opens as the target, as
        # every prompt does. Only an explicit yes that still names this app
        # may keep it: on a no, a timeout, EOF, Ctrl+C, an exception, or a
        # yes after the app in front changed (`adopt_changed`), the target
        # is dropped. A refusal can become "skipped: interrupted" (mouse input
        # while answering) and the run goes on: the next keyboard line before
        # a new prompt must then be refused (`no_target`), never sent to it.
        adopted = False
        try:
            if not await self._ask_terminal(confirm, cmd, verdict):
                return "adopt_declined"
            target, answered_in = self._refocus_target, self._answered_in
            if self._target_pending or target != adopt_target or answered_in is None or target == answered_in:
                return "adopt_changed"
            adopted = True
            return None
        finally:
            if not adopted:
                self._refocus_target = None
                self._target_pending = False
                self._log("refocus", line=cmd.verb, result="adopt_target_dropped")

    async def _refocus(self, cmd: Command) -> str | None:
        """Issue #236: before the first keyboard line after a terminal
        confirmation, bring the target app back to the front and check it is
        frontmost. Returns TARGET_NOT_IN_FRONT when it cannot (the line must
        not be sent), else None. Also refused: no target (the frontmost app
        could not be read) and a target that is the app the user answered in
        (the terminal was in front when the prompt opened), since typing
        there is what this guards against; the app the user answered in
        could not be read (the terminal check cannot be made); a third app
        in front, neither the target nor the app the user answered in, when
        no click is pending (a dialog that came forward on its own), or
        unreadable. With a pending target (`_retarget`: a click left the
        terminal in front): the terminal or the old target in front is
        refused (the click brought nothing that can be confirmed), and any
        other app in front is adopted as the target only after the user says
        yes at a terminal prompt (`_ask_to_adopt`; system agents and an
        unreadable bundle id are refused without asking). On success the target is kept in `_send_to`
        for `_still_in_front`."""
        if not self._refocus_due or self.front_app is None or not sends_keys(cmd) or self._stopping():
            return None
        target, answered_in = self._refocus_target, self._answered_in
        if target is None or answered_in is None or target == answered_in:
            if target is None:
                result = "no_target"
            elif answered_in is None:
                result = "answered_in_unknown"
            else:
                result = "target_is_terminal"
            return self._refuse_keys(cmd, result)
        front = await asyncio.to_thread(read_front_target, self.front_app)
        if self._target_pending:
            if front is None or front == answered_in:
                return self._refuse_keys(cmd, "pending_terminal_in_front")
            if front == target:
                return self._refuse_keys(cmd, "pending_old_target_in_front")
            why = await self._ask_to_adopt(cmd, front)
            if why is not None:
                return self._refuse_keys(cmd, why)
            if self._stopping():
                return None  # stopped during the ask: the stop check skips the line
            # A yes for this app: the ask recorded it as the target (clearing
            # pending) and the app the user answered in.
            target, answered_in = self._refocus_target, self._answered_in
            front = await asyncio.to_thread(read_front_target, self.front_app)
            if front != target and front != answered_in:
                return self._refuse_keys(cmd, "other_app_in_front")
            self._log("refocus", line=cmd.verb, result="adopted")
        elif front != target and front != answered_in:
            return self._refuse_keys(cmd, "other_app_in_front")
        how = await asyncio.to_thread(bring_to_front, self.front_app, target)
        self._log("refocus", line=cmd.verb, result="ok" if how else "not_in_front", via=how)
        if not how:
            return self._refuse_keys(cmd, None)
        self._refocus_due = False
        self._send_to = target
        return None

    async def _still_in_front(self, cmd: Command) -> str | None:
        """Issue #236: right before a refocused keyboard line is sent, read
        the front app once more. Another app may have come forward during or
        after the activation (a late window from an earlier click): refused,
        TARGET_NOT_IN_FRONT. No refocus for this line: None."""
        target = self._send_to
        if target is None or self.front_app is None:
            return None
        front = await asyncio.to_thread(read_front_target, self.front_app)
        if front == target:
            return None
        self._refocus_due = True
        return self._refuse_keys(cmd, "moved_before_send")

    async def _check_local_focus_before_send(
        self,
        cmd: Command,
        planned: tuple[tuple[int, int, int] | None, dict] | None,
    ) -> str | None:
        """Re-read the local focus probe right before sending a live keyboard
        line that relied on it at `_plan` time, closing the TOCTOU window where
        another window, menu, or field steals focus during risk assessment."""
        if planned is None or self._focus_reader is None or self.cfg.dry_run:
            return None
        current = await asyncio.to_thread(self._read_local_focus_snapshot)
        if current == planned:
            return None
        msg = "keyboard focus moved after the line was checked; nothing was sent"
        self._log("focus_moved", line=cmd.verb)
        self.print(f"  REFUSED {cmd.verb} line: {msg}")
        return msg

    def _refuse_keys(self, cmd: Command, result: str | None) -> str:
        if result is not None:
            self._log("refocus", line=cmd.verb, result=result)
        self.print(f"  REFUSED {cmd.verb} line: {TARGET_NOT_IN_FRONT}")
        return TARGET_NOT_IN_FRONT

    async def _retarget(self, cmd: Command) -> None:
        """Issue #236: an approved line that may bring another app forward (a
        click, `open`) ran after a prompt and before any keyboard line. Wait
        briefly for the front app to change from the one the user answered
        in, and record it as the target, so a keyboard line after the user
        goes back to the terminal is sent to that app, not to the app
        recorded at the prompt. Still the terminal when the wait ends: the
        target is pending (the app the click brings may come later; see
        `_refocus`). Not readable: no target (the keyboard line is refused). The app the
        user answered in unknown: nothing to compare with, so no retarget
        (the keyboard line is refused in `_refocus`)."""
        if not self._refocus_due or self.front_app is None or sends_keys(cmd) or not moves_focus(cmd):
            return
        if self._answered_in is None:
            return
        front = await asyncio.to_thread(self._front_after_line)
        if front is None or front != self._answered_in:
            self._refocus_target = front
            self._target_pending = False
            self._log("refocus", line=cmd.verb, result="retarget" if front is not None else "no_target")
        else:
            # A second click that leaves the terminal in front re-arms pending
            # from this click (log only).
            result = "pending_rearmed" if self._target_pending else "pending"
            self._target_pending = True
            self._log("refocus", line=cmd.verb, result=result)

    def _front_after_line(self) -> FrontTarget | None:
        assert self.front_app is not None
        front = None
        for i in range(max(1, round(RETARGET_WAIT_S / RETARGET_POLL_S))):
            if i:
                time.sleep(RETARGET_POLL_S)
            front = read_front_target(self.front_app)
            if front is not None and front != self._answered_in:
                return front
        return front

    async def _dispatch(
        self,
        cmd: Command,
        timing: ActionTiming,
        frame: Frame,
        assessment: asyncio.Task | None = None,
        plan: dict | None = None,
    ) -> None:
        """Gate and run one line. `plan` is the `_plan(cmd)` the caller made
        for `assessment`; a fast line checked again gets the same keywords."""
        if self._stopping():
            self._not_run(cmd)
            self.confirmed.append(f"{cmd.as_written} (skipped: interrupted)")
            if assessment is not None:
                assessment.cancel()
            return
        self._turn_verbs.add(cmd.verb)
        if self.refuses(cmd):
            first_refusal = not self._refused_turn and not self.cfg.guide
            self._refuse(cmd, timing, assessment)
            if first_refusal:
                await self._release_held_keys(timing, frame)
            return
        if "draw_checked" not in timing.extra and self.refuses_draw(cmd, timing, assessment):
            return
        if "stroke_checked" not in timing.extra and self.skips_past_stroke_limit(cmd, timing, assessment):
            return
        if not self._releasing and cmd.verb == "open":
            open_key = _repeat_key(cmd)
            if open_key in self._turn_opened:
                self._not_run(cmd)
                if assessment is not None:
                    assessment.cancel()
                await self.gate.finalize(cmd, Verdict("deny", "duplicate open in same turn"))
                timing.dispatched_t = self.clock.now()
                timing.extra["verdict"] = "deny"
                timing.extra["repeat_skipped"] = True
                self.confirmed.append(f"{cmd.as_written} (skipped: already opened in this turn)")
                self.print(f"  SKIPPED {cmd.raw}: duplicate open in same turn")
                self._log("repeat_skipped", line=cmd.raw, reason="duplicate_open_same_turn")
                self._finish_timing(timing)
                return
            target = cmd.args["text"].strip()
            front = self.frontmost_app() if not self.cfg.background and not self.cfg.dry_run else None
            if open_key in self._task_opened and front and _same_named_app(target, front):
                self._not_run(cmd)
                if assessment is not None:
                    assessment.cancel()
                await self.gate.finalize(cmd, Verdict("deny", "app already open and in front"))
                timing.dispatched_t = self.clock.now()
                timing.extra["verdict"] = "deny"
                timing.extra["repeat_skipped"] = True
                if self._repeats(cmd):
                    self._repeat_blocked.append(_redacted_action(cmd))
                clean_front = plain_note(front) or front
                new_doc = "cmd+n" if resolve_platform(self.cfg.platform) == "macos" else "ctrl+n"
                self.confirmed.append(f"{cmd.as_written} (skipped: {clean_front} is already open and in front)")
                self.feedback.append(
                    f"{cmd.as_written} was skipped because {clean_front} is already open and in front. "
                    f"Do not call open again: use {new_doc} for a new document/window or proceed to the next step."
                )
                self.print(f"  SKIPPED {cmd.raw}: already open and in front ({clean_front})")
                self._log("repeat_skipped", line=cmd.raw, reason="already_open_frontmost")
                self._finish_timing(timing)
                return
        if not self._releasing and cmd.verb in MUTATING and self._repeats(cmd):
            self._not_run(cmd)
            if assessment is not None:
                assessment.cancel()
            # Close the client's pending check without asking or posting the action.
            await self.gate.finalize(cmd, Verdict("deny", "repeated action"))
            timing.dispatched_t = self.clock.now()
            timing.extra["verdict"] = "deny"
            timing.extra["repeat_skipped"] = True
            self._repeat_blocked.append(_redacted_action(cmd))
            self.confirmed.append(f"{cmd.as_written} (skipped: the same action already ran in the last two turns)")
            self.print(f"  SKIPPED {cmd.raw}: repeated")
            self._log("repeat_skipped", line=cmd.raw)
            self._finish_timing(timing)
            return
        if (
            not self._releasing
            and cmd.verb in MUTATING
            and not self.cfg.guide
            and not self.cfg.dry_run
            and self._recover.blocks(cmd.verb, self._line_key(cmd))
        ):
            # recover.py: this line ran in the last turns and nothing changed.
            key = self._line_key(cmd)
            self._turn_recover_keys.append((key, cmd.verb))
            self._not_run(cmd)
            # Recover counts its own skipped lines in TurnOutcome.acts (not in not_run).
            self._turn_not_run.discard(key)
            if assessment is not None:
                assessment.cancel()
            await self.gate.finalize(cmd, Verdict("deny", "repeated action"))
            timing.dispatched_t = self.clock.now()
            timing.extra["verdict"] = "deny"
            timing.extra["repeat_skipped"] = True
            timing.extra["recover_skipped"] = True
            self._turn_recover_skips += 1
            self.confirmed.append(f"{cmd.as_written} (skipped: it changed nothing in the last turns)")
            self.print(f"  SKIPPED {cmd.raw}: changed nothing in the last turns")
            self._log("recover_skipped", line=cmd.raw, turn=self._turn_no)
            self._finish_timing(timing)
            return
        if not self._releasing and cmd.verb in MUTATING:
            self._turn_recover_keys.append((self._line_key(cmd), cmd.verb))
        self._showed = True
        if cmd.verb == "inspect":
            self._inspected = True
        cmd = self._snap(cmd)
        if cmd.verb == "point":
            if assessment is not None:
                assessment.cancel()  # each line the pointer returns is gated on its own
            await self._point(cmd, timing, frame)
            return
        if cmd.verb == "escalate":
            # Brain-internal handoff from System 1 to System 2 deliberate planning:
            # never crosses the wire to clients and posts no OS input.
            if assessment is not None:
                assessment.cancel()
            reason = (cmd.args.get("text") or "").strip() or "requested deliberate planning"
            self._escalate_reason = reason
            timing.dispatched_t = self.clock.now()
            timing.extra["verdict"] = "allow"
            self.confirmed.append(f"{cmd.as_written} (escalated)")
            self.print(f"  escalate -> deliberate planner: {reason}")
            self._log("escalate", reason=reason[:200])
            self._finish_timing(timing)
            return
        # A note belongs to the task at dispatch, even if the active task
        # changes while we wait for the client to accept the command. A CLI
        # run keeps its notes on its own task (note_task_id).
        note_task_id: int | None = None
        if cmd.verb == "note":
            if self.note_task_id is not None:
                note_task_id = self.note_task_id
            else:
                active = self.tasks.active()
                note_task_id = active.id if active else None
        if cmd.verb == "task":
            self._task_cmd(cmd)
        elif cmd.verb == "say":
            self.print(f'say: "{cmd.args["text"]}"')
            self.said.append(cmd.args["text"])
        elif cmd.verb in ("answer", "el_answer"):
            self.print(f"answer: {len(cmd.args['text'])} chars")
            self.said.append(cmd.args["text"])
        elif cmd.verb == "inspect":
            self._inspect(cmd, frame)
        elif cmd.verb == "done":
            self._done_summary = cmd.args["text"] or "done"

        if assessment is None:
            context = f"Task: {self.task}\nRecent: {'; '.join(self.confirmed[-4:])}"
            plan = self._plan(cmd)
            assessment = asyncio.ensure_future(self.gate.assess(cmd, frame, context, **plan))
        recheck = False
        carried = self._carried_plans.pop(id(cmd), None)
        if carried is not None:
            carried_gen, carried_el, carried_app = carried
            override = (
                [] if self._focus_not_run_gen != carried_gen else self._carried_focus_override(carried_el, carried_app)
            )
            if override is not None:
                assessment.cancel()
                plan = {**(plan or {}), "targets": override}
                if "app" in plan:
                    plan["app"] = None
                recheck = True
        mouse = cmd.verb in ("hold", "release") and cmd.args.get("key") == "mouse"
        hold_at = self._hold_points.pop(id(cmd), None) if mouse and cmd.verb == "hold" else None
        held = set(self.gate.held)  # restored if a stop skips this line after finalize
        if mouse and cmd.verb == "hold" and hold_at is None:
            # With no known point, a refused release could not move back to
            # where the button went down: refuse the hold instead.
            assessment.cancel()
            verdict = Verdict("deny", "hold mouse needs a move or click first, so a refused release can let go safely")
            self.feedback.append(
                f"{cmd.as_written} refused: move the pointer to the start point first (move X Y), then hold mouse."
            )
        else:
            if recheck:
                context = f"Task: {self.task}\nRecent: {'; '.join(self.confirmed[-4:])}"
                assessed = await self.gate.assess(cmd, frame, context, **(plan or {}))
            else:
                assessed = await assessment
            verdict = await self._finalize(cmd, assessed)
        timing.extra["verdict"] = verdict.action
        if verdict.fast:
            timing.extra["risk_backend"] = verdict.backend
        if verdict.risk is not None:
            timing.extra["risk"] = round(verdict.risk, 3)
            timing.extra["risk_ms"] = round(verdict.decision_ms or 0, 1)
            timing.extra["risk_backend"] = verdict.backend
        if verdict.action == "deny":
            if getattr(verdict, "declined", False):
                self._confirmation_refused = True
            self._turn_refused[self._line_key(cmd)] = verdict.reason or "denied"
            if cmd.verb in draw.ALL_DRAW_VERBS:
                self.draw_budget.release(cmd)
            timing.dispatched_t = self.clock.now()
            timing.extra["reason"] = verdict.reason
            self.confirmed.append(f"{cmd.as_written} (denied: {verdict.reason})")
            self.print(f"  DENIED {cmd.raw}: {verdict.reason}")
            self._finish_timing(timing)
            lets_go = cmd.verb == "release" and (
                cmd.args.get("key") == "mouse" or (cmd.args.get("key") == "all" and self._held_at is not None)
            )
            if lets_go:
                await self._release_where_pressed(cmd, timing, frame)
            elif mouse and cmd.verb == "hold":
                self._planned_held.discard("mouse")  # the button never went down
            self._not_run(cmd)  # the planned focus never happened
            self._stop_on_refused(cmd, f"{cmd.verb} denied")  # after the let-go above, which a stop would skip
            return
        self._send_to = None
        planned_local_focus = self._local_focus_plans.pop(id(cmd), None)
        refocus_error = await self._refocus(cmd)
        if self._stopping():
            # Stopped while the gate ran (a decider call, a confirmation):
            # a stopped run sends nothing more.
            self._skip_stopped(cmd, timing, held)
            return
        refocus_error = refocus_error or await self._still_in_front(cmd)
        if refocus_error is None:
            refocus_error = await self._check_local_focus_before_send(cmd, planned_local_focus)
            if self._stopping():
                self._skip_stopped(cmd, timing, held)
                return
        changes0 = getattr(self.ring, "changes", None)  # counted, not timed: see _settle
        seq0 = getattr(self.ring, "seq", None)
        self._frame_before_send = self.ring.newest()
        t = getattr(self.elements, "latest", None)
        els = getattr(t, "elements", None)
        table0 = None
        if t is not None and isinstance(els, dict) and not getattr(t, "truncated", False):
            table0 = (dict(els), t.width, t.height)
        if refocus_error:
            res = ExecResult(cmd, error=refocus_error)
        elif cmd.verb == "wait":
            res = await self._wait_line(cmd, frame, verdict)
        elif cmd.verb in ("wait_for", "wait_gone"):
            res = await self._wait_semantic_line(cmd, frame, verdict)
        else:
            res = await self.executor.execute(
                replace(cmd, args={**cmd.args, "ax_only": True}) if verdict.fast else cmd, frame
            )
        if res.error == STOPPED_BEFORE_SEND:
            self._skip_stopped(cmd, timing, held)  # the sink saw the stop before it posted
            return
        if verdict.fast and res.error and res.error.startswith(AX_FOCUS_FAILED):
            # The fast path assumed AX focus. The field refused it, and the
            # client did not fall back to a click or keys at the element's
            # centre (`ax_only`). Check the line the normal way (the decider,
            # and the user if it asks), then send it without the flag.
            self.print(f"  {cmd.raw}: AX focus failed, checking it the normal way")
            self._log("fast_path_fallback", line=cmd.raw)
            context = f"Task: {self.task}\nRecent: {'; '.join(self.confirmed[-4:])}"
            again = await self.gate.assess(cmd, frame, context, allow_fast=False, **(plan or {}))
            verdict = await self._finalize(cmd, again)
            timing.extra["verdict"] = verdict.action
            timing.extra["risk_backend"] = verdict.backend
            if verdict.risk is not None:
                timing.extra["risk"] = round(verdict.risk, 3)
            if verdict.action == "deny":
                timing.extra["reason"] = verdict.reason
                res = ExecResult(cmd, error=f"denied: {verdict.reason}")
            elif self._stopping():
                self._skip_stopped(cmd, timing, held)  # stopped during the re-check: no re-send
                return
            elif refocus_error := await self._refocus(cmd):  # the re-check may have asked
                res = ExecResult(cmd, error=refocus_error)
            elif self._stopping():
                self._skip_stopped(cmd, timing, held)
                return
            elif refocus_error := await self._still_in_front(cmd):
                res = ExecResult(cmd, error=refocus_error)
            elif refocus_error := await self._check_local_focus_before_send(cmd, planned_local_focus):
                res = ExecResult(cmd, error=refocus_error)
            elif self._stopping():
                self._skip_stopped(cmd, timing, held)
                return
            else:
                res = await self.executor.execute(cmd, frame)
                if res.error == STOPPED_BEFORE_SEND:
                    self._skip_stopped(cmd, timing, held)
                    return
        timing.dispatched_t = res.posted_t if res.posted_t is not None else self.clock.now()
        if moves_focus(cmd):
            self._note_focus_moved()
        if res.error is None:
            await self._retarget(cmd)
        if mouse and res.error is None:
            self._held_at = hold_at if cmd.verb == "hold" else None
        elif cmd.verb == "release" and cmd.args.get("key") == "all" and res.error is None:
            self._held_at = None
        if cmd.verb in MUTATING:
            # The settle wait is for the last line sent, failed or not; the
            # no-change check is for the last line that succeeded (#263): its
            # post time, seq and change count always describe that one line.
            self._last_dispatch_t = timing.dispatched_t
            self._last_dispatch_client_t = res.posted_client_t
            returned = cmd.verb == "press" and bool(RETURN_KEYS & {str(k).lower() for k in cmd.args.get("keys", ())})
            self._return_t = timing.dispatched_t if returned and res.error is None else None
            if res.error is None:
                if not self.cfg.dry_run:
                    self._action_acknowledged = True
                self._ever_mutated = True
                self._last_mutating_cmd, self._changes_at_mutation = cmd, changes0
                self._held_at_mutation = frozenset(self.gate.held_keys())
                self._seq_at_mutation = seq0
                self._last_posted_client_t = res.posted_client_t
                self._last_posted_t = timing.dispatched_t
                self._table_at_mutation = table0
                self._input_seq = seq0
                self._input_client_t = res.posted_client_t
        observed = res.observed if isinstance(getattr(res, "observed", None), dict) else {}
        if res.error is None and (observed.get("verified") is True or getattr(res, "opened_app", None)):
            self._verified_action = True
        rb = await self._read_back(cmd, res, verdict) if res.error is None else None
        if rb is not None:
            if rb.status == readback.OK:
                self._verified_action = True
            if rb.failed:
                stops = self._batch or rb.kind != "change" or self.cfg.read_back_stop_on_change
                fb = rb.feedback if stops else rb.feedback.replace(readback.REST_NOT_RUN, "")
                if fb and fb not in self.feedback:
                    self.feedback.append(fb)
                if stops:
                    first_stop = not self._refused_turn
                    self._refused_turn = True
                    self._batch_stop = True
                    timing.extra["read_back_stop"] = rb.kind
                    self._log("read_back_stop", verb=cmd.verb, kind=rb.kind)
                    if first_stop:
                        await self._release_held_keys(timing, frame)
        if self._batch and (
            res.error
            or getattr(res, "opened_app", None)
            or verdict.action in ("confirm", "deny")
            or any(observed.get(k) for k in ("window", "dialog", "sheet", "menu", "list"))
        ):
            self._batch_stop = True
        if cmd.verb in MUTATING or cmd.verb in draw.ALL_DRAW_VERBS:
            rec = table_proof.record_for(self)
            rec.note(
                self._turn_no,
                cmd,
                verdict,
                res.error,
                self.table,
                self.task or "",
                observed=getattr(res, "observed", None),
            )
            if res.error is None and cmd.verb in MUTATING:
                self._ran_action = True
        if cmd.verb in ("say", "answer", "el_answer") and res.error is None:
            self._answer_said = True
        status = "ok" if res.error is None else f"error: {res.error}"
        if self.cfg.dry_run and res.events:
            status = "ok, simulated"
        if verdict.action == "confirm":
            status += ", would ask user" if self.cfg.dry_run else ""
        self._note_confirmed(cmd, status)
        if res.error is None:
            self._note_row_click(cmd, res)
        self._report(cmd, res.events, verdict, timing)
        if cmd.verb == "note" and res.error is None:
            self.tasks.note_for(note_task_id, cmd.args["text"])
        if cmd.verb in ("answer", "el_answer") and res.error is None:
            self._answered = True
        if cmd.verb == "open" and res.error is None:
            open_key = _repeat_key(cmd)
            self._turn_opened.add(open_key)
            # A URL names a resource, not the browser or mail app that handles it.
            if SCHEME.match(cmd.args["text"].strip()):
                self._opened = None
            else:
                self._task_opened.add(open_key)
                self._opened = res.opened_app or cmd.args["text"]
        if res.error:
            timing.extra["error"] = res.error
            self._turn_refused[self._line_key(cmd)] = res.error
            self._not_run(cmd)
            if cmd.verb in draw.ALL_DRAW_VERBS:
                self.draw_budget.release(cmd)  # not on screen: its kept slot is free
            self.feedback.append(f"{cmd.as_written} failed: {res.error}")
            if not self._batch:
                self._stop_on_refused(cmd, f"{cmd.verb} failed: {res.error}")
        self._finish_timing(timing)

    async def _read_back(self, cmd: Command, res: ExecResult, verdict: Verdict) -> readback.Readback | None:
        """Per-step readback hook (brain/readback.py). Off by default unless
        `BrainConfig.read_back` is enabled or overridden in tests."""
        return None

    async def _dispatch_named(self, cmd: Command, timing: ActionTiming, frame: Frame) -> None:
        """`press "Name"` (named_press.py): wait, bounded, for the control
        to appear and settle, then dispatch as `press #N` through the normal gate."""
        if self._stopping() or self.refuses(cmd):
            await self._dispatch(cmd, timing, frame)
            return
        t0 = time.monotonic()
        self._named_waiting = True
        try:
            res, resolved, at = await self._resolve_named(cmd)
        finally:
            self._named_waiting = False
        waited = time.monotonic() - t0
        timing.extra["named"] = {"kind": res.kind, "waited_ms": round(waited * 1000)}
        self._log("named_press", kind=res.kind, waited_ms=round(waited * 1000), role=cmd.args.get("role"))
        if resolved is None or at is None:
            if self._stopping():
                self._not_run(cmd)
                timing.dispatched_t = self.clock.now()
                timing.extra.update(verdict="deny", skipped=True)
                self.confirmed.append(f"{cmd.as_written} (skipped: interrupted)")
                self._finish_timing(timing)
                return
            await self._named_refused(cmd, timing, frame, res, waited)
            return
        resolved.comment = cmd.comment
        self.print(f"  {cmd.as_written} -> {resolved.raw} ({element_text(resolved)})")
        self._named_lines.add(id(resolved))
        turn_table = self.table
        self.table = at
        try:
            plan = self._plan(resolved)
        finally:
            self.table = turn_table
        context = f"Task: {self.task}\nRecent: {'; '.join(self.confirmed[-4:])}"
        frame_now = self.ring.newest() or frame
        assessment = asyncio.ensure_future(self.gate.assess(resolved, frame_now, context, **plan))
        await self._dispatch(resolved, timing, frame_now, assessment, plan)

    async def _resolve_named(self, cmd: Command):
        """Wait (bounded by NAMED_WAIT_S) for `press "Name"` to resolve to one
        control on a fresh, settled element table."""
        name, role = cmd.args["name"], cmd.args.get("role")
        if self.elements is None:
            return (
                named_press.Resolution(
                    reason="not supported here: this session reads no element tables; use #N or coordinates",
                    kind="no_table",
                ),
                None,
                None,
            )
        planned = self.table
        planned_layers = (
            frozenset(el["layer"] for el in planned.elements.values() if el.get("layer"))
            if planned is not None
            else frozenset()
        )
        since = self._last_dispatch_t
        acted = since is not None and self._turn_request_t is not None and since >= self._turn_request_t
        res = named_press.Resolution(reason="no element table for the screen now", kind="no_table")
        found_at: dict[tuple[str, int], tuple[float, int]] = {}
        held: tuple[str, float] | None = None
        loop = asyncio.get_running_loop()
        start = loop.time()
        end = start + named_press.NAMED_WAIT_S
        while True:
            if self._stopping():
                return res, None, None
            now = loop.time()
            frame = self.ring.newest()
            table = self.elements.for_frame(frame.width, frame.height) if frame is not None else None
            fresh = (
                table is not None
                and frame is not None
                and table.frame_seq >= frame.seq
                and (not acted or shows_after(frame, since, self._last_dispatch_client_t))
            )
            if fresh:
                same = planned is not None and table.table == planned.table
                res = named_press.resolve(table, name, role, None if same else planned_layers)
                if res.found:
                    key = (table.table, res.n)
                    first, seq0 = found_at.setdefault(key, (now, table.frame_seq))
                    what = element_describe(table.elements[res.n])
                    if held is None or held[0] != what:
                        held = (what, now)
                    settled = (same and not acted) or now - held[1] >= named_press.NAMED_SEEN_S
                    if res.by_start:
                        settled = settled or (not same and now - first >= named_press.RESULTS_QUIET_S)
                    else:
                        settled = (
                            settled or table.frame_seq > seq0 or now - first >= named_press.NAMED_QUIET_S or now >= end
                        )
                    if settled:
                        line = parse_line(
                            f"press #{res.n}",
                            width=table.width,
                            height=table.height,
                            index=cmd.index,
                            elements=table,
                        )
                        if isinstance(line, Command):
                            line.source = cmd.as_written
                            return res, line, table
                        res = named_press.Resolution(reason=line.reason if line else "not pressable", kind="missing")
                    elif now >= end:
                        res = named_press.Resolution(
                            reason=f'the results were still loading around "{name}"',
                            kind="loading",
                            candidates=[f"#{res.n} {what}"],
                        )
                else:
                    held = None
                    if same and not acted and res.kind in ("ambiguous", "secure", "hidden"):
                        return res, None, None
                    if (
                        same
                        and not acted
                        and res.kind == "missing"
                        and (cut_short_app_list(table) or settings_pane_unlisted(table, name) is not None)
                    ):
                        return res, None, None
                    if res.kind in named_press.SEEN_KINDS and now - start >= named_press.NAMED_SEEN_S:
                        return res, None, None
            elif frame is not None and table is None and self.elements.received == 0:
                res = named_press.Resolution(
                    reason="not supported here: the client sends no element tables; use #N or coordinates",
                    kind="no_table",
                )
                return res, None, None
            if now >= end:
                return res, None, None
            await asyncio.sleep(min(0.05, max(0.0, end - now)))

    async def _named_refused(
        self, cmd: Command, timing: ActionTiming, frame: Frame, res: named_press.Resolution, waited: float
    ) -> None:
        self._not_run(cmd)
        timing.dispatched_t = self.clock.now()
        timing.extra.update(verdict="deny", named_refused=res.kind)
        first = not self._refused_turn
        self._refused_turn = True
        self.confirmed.append(f"{cmd.as_written} (not run: {res.reason})")
        self.feedback.append(named_press.refusal(cmd.as_written, res, waited))
        if res.kind == "missing" and self.elements is not None and (frame_now := self.ring.newest()) is not None:
            pane = settings_pane_unlisted(self.elements.for_frame(frame_now.width, frame_now.height), cmd.args["name"])
            if pane is not None and pane not in self.feedback:
                self.feedback.append(pane)
        self.print(f"  NOT RUN {cmd.as_written}: {res.reason}")
        self._log("named_refused", kind=res.kind, waited_ms=round(waited * 1000), candidates=len(res.candidates))
        self._finish_timing(timing)
        if first:
            await self._release_held_keys(timing, frame)

    def _stop_on_refused(self, cmd: Command, why: str) -> None:
        # A release counts too: a declined `release mouse` lets go where the
        # button went down, not where the plan dropped it.
        if self.stops_on_refused_line and (cmd.verb in MUTATING or cmd.verb == "release"):
            self.killswitch.trigger(why)

    async def _point(self, cmd: Command, timing: ActionTiming, frame: Frame) -> None:
        """Hand one instruction to the pointer lane; gate and run each line it returns."""
        timing.extra["verdict"] = "allow"
        if self.pointer is None:
            timing.dispatched_t = self.clock.now()
            timing.extra["error"] = "no_pointer"
            self.confirmed.append(f"{cmd.raw} (error: no pointer lane)")
            self.feedback.append(
                "point is unavailable here: it needs FREEFALL_POINTER and a client with a target app. "
                "Use click/move/scroll lines instead."
            )
            self._finish_timing(timing)
            return
        sub_index = 0

        async def dispatch(line: str) -> bool:
            nonlocal sub_index
            if self.killswitch.stopped or self.interrupted.is_set():
                return False
            f = self.ring.newest() or frame
            sub = parse_line(line, width=f.width, height=f.height, platform=self.cfg.platform)
            if not isinstance(sub, Command) or sub.verb == "point":
                return False
            sub_index += 1
            now = self.clock.now()
            t = ActionTiming(timing.turn, timing.index, f"{line}  [point {sub_index}]", f.t, now, now, now, now)
            self.print(f"  point -> {line}")
            try:
                await self._dispatch(sub, t, f)
            except Exception:
                # The pointer lane may swallow it (Dexter's sender does): a
                # line that raised is a failed line, so the run stops.
                if self.stops_on_refused_line:
                    self.killswitch.trigger(f"{line} inside {cmd.raw} failed with an error")
                raise
            last = self.timings[-1] if self.timings else None
            ok = last is t and t.extra.get("verdict") != "deny" and not t.extra.get("error")
            if not ok and self.stops_on_refused_line:
                self.killswitch.trigger(f"{line} inside {cmd.raw} was denied or failed")
            return ok

        instruction = cmd.args["text"]
        self.print(f"point: {instruction!r} -> {self.pointer.name}")
        result = await self.pointer.point(
            instruction,
            frames=self.ring,
            dispatch=dispatch,
            should_stop=lambda: self.killswitch.stopped or self.interrupted.is_set(),
            stop_after_press=self.cfg.dry_run,
        )
        timing.dispatched_t = self.clock.now()
        summary = result.summary()
        self.print(f"  {summary}")
        self.confirmed.append(f"{cmd.raw} ({summary})")
        if result.status not in ("done", "pressed"):
            self.feedback.append(f"{cmd.raw} ended: {result.status} {result.detail}".strip())
        if result.status in ("error", "stopped"):
            timing.extra["error"] = f"point_{result.status}"
        self._log(
            "point",
            instruction=instruction,
            status=result.status,
            detail=result.detail,
            steps=result.steps,
            step_ms=[round(v, 1) for v in result.step_ms],
            inference_ms=[round(v, 1) for v in result.inference_ms],
            setup_ms=round(result.setup_ms, 1),
            first_press_ms=result.first_press_ms,
            lines=result.lines,
        )
        self.last_point = result
        self._finish_timing(timing)

    def _report(self, cmd: Command, events: list[OSEvent], verdict: Verdict, timing: ActionTiming) -> None:
        gate = verdict.action
        if verdict.risk is not None:
            gate += f" risk={verdict.risk:.2f} ({verdict.backend}, {verdict.decision_ms:.0f} ms)"
        if verdict.fast or verdict.action == "confirm":
            gate += f" [{verdict.reason}]"
        evs = " ".join(e.describe() for e in events if e.kind != "sleep")
        if self.cfg.show_events and evs:
            prefix = "would post" if self.cfg.dry_run else "posted"
            self.print(f"  {prefix}: {evs}")
        self.print(f"  gate: {gate} | {timing.format()}")

    def _finish_timing(self, timing: ActionTiming) -> None:
        self.timings.append(timing)

    def _task_cmd(self, cmd: Command) -> None:
        op = cmd.args["op"]
        if op == "add":
            t = self.tasks.add(cmd.args["text"])
            if self.note_task_id is not None and t.status == "active":
                self.note_task_id = t.id
            self.feedback.append(f"task #{t.id} added ({t.status})")
        elif op == "activate":
            ok = self.tasks.activate(cmd.args["id"])
            if self.note_task_id is not None and ok:
                self.note_task_id = ok.id
            self.feedback.append(f"task #{cmd.args['id']} {'activated' if ok else 'not found'}")
        elif op == "done":
            ok = self.tasks.done(cmd.args["id"])
            self.feedback.append(f"task #{cmd.args['id']} {'done' if ok else 'not found'}")

    def _inspect(self, cmd: Command, frame: Frame) -> None:
        """Crop the region from the newest frame for the next turn, plus AX info."""
        from io import BytesIO

        from PIL import Image

        a = cmd.args
        left, top = max(0, a["x"]), max(0, a["y"])
        right, bottom = min(frame.width, a["x"] + a["w"]), min(frame.height, a["y"] + a["h"])
        if right <= left or bottom <= top:
            self.feedback.append("inspect failed: region outside the screenshot")
            return
        box = (left, top, right, bottom)
        try:
            img = Image.open(BytesIO(frame.jpeg))
            crop = img.crop(box)
            if self._same_inspect(box, crop, frame):
                # A planner that cannot decide asks for the same zoom until the
                # turn limit (#2230). Say that it shows nothing new; from the
                # second repeat send no picture, so the turn stops looking the same.
                self._inspect_streak += 1
                self.feedback.append(INSPECT_REPEATED.format(box=box))
                if self._inspect_streak >= 2:
                    return
            else:
                self._inspect_streak = 0
            # Magnify thin strips (taskbars, ribbons, tab bars) by their short
            # edge while keeping the long edge within the frame width (#2083),
            # and never shrink crops that are already large and legible.
            short = max(1, min(crop.width, crop.height))
            long_ = max(1, max(crop.width, crop.height))
            scale = min(4.0, max(640 / long_, 160 / short), frame.width / long_)
            if scale > 1.0:
                crop = crop.resize((max(1, int(crop.width * scale)), max(1, int(crop.height * scale))))
            buf = BytesIO()
            crop.convert("RGB").save(buf, "JPEG", quality=80)
            self.extra_images.append(
                Frame(jpeg=buf.getvalue(), width=crop.width, height=crop.height, t=frame.t, label=f"inspect {box}")
            )
        except Exception as exc:
            self.feedback.append(f"inspect failed: {exc}")
            return
        if self.ax_chain and frame.display is not None:
            # The right and bottom edges are exclusive. Mapping uses pixel centers.
            gx, gy = Mapping.for_frame(frame).to_global((left + right - 1) / 2, (top + bottom - 1) / 2)
            try:
                chain = self.ax_chain(gx, gy)
            except Exception:
                chain = []
            if chain:
                self.feedback.append(f"AX at inspect {box} center: " + " < ".join(e.label() for e in chain[:3]))

    def _same_inspect(self, box: tuple[int, int, int, int], crop: Any, frame: Frame | None = None) -> bool:
        """Record this inspect; True when the last one asked for the same box
        of the same display and the box still shows the same picture (#2230)."""
        where: tuple = (box,)
        if frame is not None:
            shown = frame.display.display_id if frame.display is not None else frame.meta.get("display")
            where = (box, shown, frame.width, frame.height)
        thumb = crop.convert("L").resize((32, 32)).tobytes()
        last, self._last_inspect = self._last_inspect, (where, thumb)
        if last is None or last[0] != where:
            return False
        return sum(abs(a - b) for a, b in zip(last[1], thumb)) / len(thumb) < INSPECT_SAME_DIFF

    # -------------------------------------------------------------- app watch
    async def _watch_app_response(self, timing: ActionTiming) -> None:
        if timing.dispatched_t is None:
            return
        f = await self.ring.wait_change_after(timing.dispatched_t, self.cfg.app_response_timeout_s)
        if f is not None:
            timing.app_response_t = f.t
            timing.extra["app_frame_seq"] = f.seq

    # ------------------------------------------------------------------- turn
    async def _wait_frames(self) -> str | None:
        """While the client holds screen frames, no turn starts: the newest
        frame is from before the hold and may be stale. Once frames flow
        again, wait for one newer than the hold. Returns the reason when the
        run gives up: the hold outlasted frames_held_max_s, or the run was
        stopped or taken over while it waited."""
        held = self.frames_held() if self.frames_held else None
        if held is None:
            return None
        reason, since = held
        self.print(f"waiting: the app is holding screen frames ({reason})")
        self._log("frames_held", reason=reason)
        deadline = self.clock.now() + self.cfg.frames_held_max_s
        while self.frames_held and (held := self.frames_held()) is not None:
            reason, since = held
            if self.clock.now() >= deadline or self._stopping():
                return reason
            await asyncio.sleep(0.1)
        # Arrival time, not seq: a capture restart numbers frames from 1 again.
        # A hold that cleared just before the deadline still gets a fair wait.
        fresh = await self.ring.wait_for(
            lambda f: self._stopping() or (not (self.frames_held and self.frames_held()) and f.t > since),
            max(2.0, deadline - self.clock.now()),
            poll=0.1,
        )
        return None if fresh is not None and not self._stopping() else reason

    def _frames_held_now(self) -> bool:
        return self.frames_held is not None and self.frames_held() is not None

    def _turn_reasoning_effort(self, task_text: str) -> str:
        """Effort for this turn under adaptive reasoning (#1461).

        Deterministic router first (offline risk words on the task), then
        the previous turn's gate verdict: a confirm/deny last turn means
        this turn is handling something consequential, so it thinks harder.
        Returns "" when adaptive reasoning is off (provider default)."""
        if not self.cfg.adaptive_reasoning:
            return ""
        base = (self.cfg.reasoning_effort or "none").strip()
        high = (self.cfg.reasoning_effort_high or "medium").strip()
        from ..decide.local import risky

        escalate = risky(task_text)
        if not escalate:
            for t in reversed(self.timings):
                verdict = t.extra.get("verdict")
                if verdict in ("confirm", "deny"):
                    escalate = True
                break
        return high if escalate else base

    def _reflect_enabled(self) -> bool:
        """Whether System 2 post-action low-thinking reflection is enabled for this run."""
        if self.cfg.guide or self.cfg.dry_run:
            return False
        mode = (self.cfg.post_reflect or "off").strip().lower()
        if mode in ("off", "false", "0", "none"):
            return False
        if mode in ("smart", "always", "on", "true", "1"):
            return True
        # "auto": enable on real vision-language providers; keep scripted fake: tests predictable.
        name = str(getattr(self.provider, "name", "") or "").lower()
        return not name.startswith("fake:")

    def _build_stable_system_prompt(self, table) -> str:
        """Build Message 0 system prompt, keeping it byte-for-byte immutable across turns
        whenever rolling KV memory or System 2 reflection is active."""
        stable = self.cfg.rolling_memory or self._reflect_enabled()
        if stable:
            if self._prompt_elements_enabled is None:
                self._prompt_elements_enabled = bool(self.elements is not None) or bool(table)
            use_elements = self._prompt_elements_enabled
        else:
            use_elements = bool(table)
        prompt = system_prompt(
            self.space,
            pointer=self.pointer is not None and not self.cfg.guide,
            elements=use_elements,
            guide=self.cfg.guide,
            platform=self.cfg.platform,
            language=self.cfg.language,
            app_client=self.cfg.app_client,
            draw=self.cfg.draw,
            draw_visible=self.cfg.draw_visible,
            named=self.cfg.named_press and not self.cfg.guide,
        )
        if note := getattr(self.provider, "planner_note", ""):
            prompt += "\n" + note
        if stable:
            self._memory.set_system_prompt(prompt)
        return prompt

    def _batch_surface(self) -> tuple:
        state = getattr(getattr(self.executor, "s", None), "state", None)
        window = None
        if isinstance(state, dict):
            window = tuple(
                state.get(k) for k in ("window_id", "window_title", "active_window", "frontmost_window", "dialog")
            )
        elif self.front_app is not None and hasattr(self.front_app, "front_window"):
            try:
                window = self.front_app.front_window()
            except Exception:
                self._batch_stop = True
        rows = self._table_now() or {}
        dialogs = tuple(
            (_el_key(row), row.get("layer"))
            for row in rows.values()
            if row.get("layer")
            or str(row.get("role", "")).lower() in {"dialog", "alert", "sheet", "axsheet", "axdialog", "popover"}
        )
        return self.frontmost_app(), getattr(getattr(self.elements, "latest", None), "app", None), window, dialogs

    async def _waits_before_planning(
        self, frames: list[Frame], frame: Frame, table: ElementTable | None
    ) -> tuple[list[Frame], Frame, ElementTable | None]:
        """Bounded pre-planning waits (search results after Return, row redraw, table-ahead frame)."""
        frames, frame, table = await self._frames_after_results(frames, frame, table)
        until = self.clock.now() + TURN_WAIT_S
        if self._row_redraw is not None:
            frames, frame, table = await self._frames_after_row_redraw(frames, frame, table, until)
        if self._view_moved:
            self._view_moved = False
            if table is None or table.table != self._table_before_move:
                frames, frame, table = await self._frames_after_table(frames, frame, table, until)
        return frames, frame, table

    @staticmethod
    def _page_of(table: ElementTable) -> tuple[str | None, frozenset[str]]:
        els = table.elements.values()
        links = frozenset(element_name(el) for el in els if el.get("role") in LINK_ROLES)
        return named_press.results_address(els), links

    async def _frames_after_results(
        self, frames: list[Frame], frame: Frame, table: ElementTable | None
    ) -> tuple[list[Frame], Frame, ElementTable | None]:
        was, sent = self._planned_page, self._return_t
        page = self._page_of(table) if table is not None else None
        self._planned_page = page
        if self.elements is None or was is None or page is None or sent is None:
            return frames, frame, table

        def loading(p: tuple[str | None, frozenset[str]]) -> bool:
            return p[0] is not None and p[0] != was[0] and p[1] <= was[1]

        if not loading(page):
            return frames, frame, table
        t0, end = self.clock.now(), sent + RESULTS_WAIT_S
        while loading(page) and not self._stopping() and (left := end - self.clock.now()) > 0:
            await asyncio.sleep(min(0.05, left))
            newer = self.elements.for_frame(frame.width, frame.height)
            if newer is not None and newer.table != table.table:
                table, page = newer, self._page_of(newer)
        waited = round(self.clock.now() - t0, 3)
        self._log("results_wait", frame_seq=frame.seq, waited_s=waited, found=not loading(page))
        frames = self.ring.latest(self.cfg.frames_per_turn)
        frame = frames[-1]
        table = await self.elements.wait_for(frame.seq, frame.width, frame.height)
        self._planned_page = self._page_of(table) if table is not None else page
        return frames, frame, table

    async def _frames_after_row_redraw(
        self, frames: list[Frame], frame: Frame, table: ElementTable | None, until: float
    ) -> tuple[list[Frame], Frame, ElementTable | None]:
        r, self._row_redraw = self._row_redraw, None
        if r is None or self.killswitch.stopped:
            return frames, frame, table
        size = (frame.width, frame.height)
        recent = [f for f in self.ring.latest(self.cfg.frames_per_turn + 16) if (f.width, f.height) == size]
        ref = next((f for f in reversed(recent) if f.t <= r.ack_t), None)
        t0 = self.clock.now()
        seen, early, got = False, False, None
        if ref is not None and r.before is not None and ref is not r.before:
            early = seen = band_changed(r.before.jpeg, ref.jpeg, r.rect, size, r.click)
        if ref is not None and not early:
            checked: set[int] = set()
            deadline = min(r.ack_t + REDRAW_WAIT_S, until)
            moved = r.ack_t
            while not self.killswitch.stopped:
                left = min(deadline, moved + REDRAW_QUIET_S) - self.clock.now()
                if left <= 0:
                    break
                got = await self.ring.wait_for(
                    lambda f: f.t > r.ack_t and id(f) not in checked and (f.width, f.height) == size, left
                )
                if got is None:
                    break
                checked.add(id(got))
                if band_changed(ref.jpeg, got.jpeg, r.rect, size, r.click):
                    seen = True
                    break
                if got.changed:
                    moved = max(moved, got.t)
        waited = round(max(0.0, self.clock.now() - t0), 3)
        self._amend_status(r.index, ROW_CHANGED_NOTE if seen else ROW_UNCHANGED_NOTE)
        self._log("row_redraw_wait", frame_seq=frame.seq, waited_s=waited, seen=seen, early=early)
        if not seen or early or got is None or self.elements is None:
            return frames, frame, table
        newest = self.ring.latest(self.cfg.frames_per_turn + 16)
        i = next((i for i, f in enumerate(newest) if f is got), None)
        if i is None:
            return frames, frame, table
        frames = newest[max(0, i + 1 - self.cfg.frames_per_turn) : i + 1]
        frame = frames[-1]
        table = await self.elements.wait_for(frame.seq, frame.width, frame.height)
        return frames, frame, table

    async def _frames_after_table(
        self, frames: list[Frame], frame: Frame, table: ElementTable | None, until: float | None = None
    ) -> tuple[list[Frame], Frame, ElementTable | None]:
        return frames, frame, table

    async def _turn(self, turn: int) -> tuple[int, bool]:
        """Run one planner turn. Returns (#commands, stopped_early)."""
        frames = self.ring.latest(self.cfg.frames_per_turn)
        frame = frames[-1]
        prev_frame = self._prev_turn_frame
        prev_cmds = list(self._prev_turn_cmds)
        prev_click_pts = list(self._prev_turn_click_pts)
        post_think_note = ""
        if self._post_think_frames:
            raw_post = [f for f in self._post_think_frames if (f.width, f.height) == (frame.width, frame.height)]
            if raw_post:
                if raw_post[-1].seq != frame.seq:
                    raw_post.append(frame)
                sampled = await asyncio.to_thread(
                    sample_motion_frames, raw_post, max_frames=3, intermediate_max_edge=640
                )
                if sampled:
                    frames = sampled
                    frame = frames[-1]
                    seq_span = f"seq={frames[0].seq}..{frames[-1].seq}" if len(frames) > 1 else f"seq={frames[-1].seq}"
                    post_think_note = (
                        f"Live screen updated while planning ({len(frames)} frame(s): {seq_span}; the last image is "
                        "the current live screen). Verify the latest screenshot before acting and re-ground coordinates "
                        "if anything moved."
                    )
            self._post_think_frames = []
        can_visual_diff = (
            not post_think_note
            and self.cfg.compare_prev_frame
            and not self.cfg.guide
            and not self.cfg.dry_run
            and self.cfg.frames_per_turn == 1
            and not self.extra_images
            and self._prev_turn_mutated
            and prev_frame is not None
            and (prev_frame.width, prev_frame.height) == (frame.width, frame.height)
        )
        compare_prev = (
            can_visual_diff
            and not self.cfg.single_frame_crosshair
            and prev_frame.seq != frame.seq
            and prev_frame.jpeg != frame.jpeg
        )
        click_marked = False
        single_post_marked = False
        missed_click_marked = False
        if can_visual_diff and self.cfg.single_frame_crosshair and prev_click_pts:
            # Single-frame post-action red crosshair calibration: marks the last click directly on
            # the current screen so the model sees both the post-action UI and exact landing point
            # with ~50% fewer vision tokens.
            marked = (
                await asyncio.to_thread(_annotate_click_points, frame, prev_click_pts)
                if len(frame.jpeg) >= 100
                else None
            )
            if marked is not None:
                frames = [marked]
                single_post_marked = True
        elif compare_prev:
            marked = (
                await asyncio.to_thread(_annotate_click_points, prev_frame, prev_click_pts)
                if prev_click_pts and len(prev_frame.jpeg) >= 100
                else None
            )
            if marked is not None:
                frames = [marked, frame]
                click_marked = True
            else:
                frames = [prev_frame, frame]
        elif can_visual_diff and prev_click_pts:
            # Previous click produced no visible screen change: still send only 1 image
            # (preserving #624 single-frame invariant), with an in-memory red crosshair
            # showing where the missed click landed.
            marked = (
                await asyncio.to_thread(_annotate_click_points, frame, prev_click_pts)
                if len(frame.jpeg) >= 100
                else None
            )
            if marked is not None:
                frames = [marked]
                missed_click_marked = True
        self.draw_budget.new_turn()
        # The element table read for this frame (the client sends it just
        # after the frame); none when the client sends no tables or its newest
        # one is for another frame size.
        self.table = await self.elements.wait_for(frame.seq, frame.width, frame.height) if self.elements else None
        frames, frame, self.table = await self._waits_before_planning(frames, frame, self.table)
        # A new turn: lines that move focus have run, and client_focus() reads
        # their time against the client's reports instead.
        if self._focus_from_client:
            self._focus = None
            self._focus_from_client = False
            self._focus_carried_app = None
        self._carried_plans.clear()
        self._local_focus_plans.clear()
        self._client_stale = False
        self._planned_held = set(self.gate.held)
        table = self.table
        self._turn_no = turn
        self._table0 = self._table_now()
        if self._start_url is None and table is not None:
            self._start_url = done_state.page_url(list(table.elements.values())) or ""
        if turn > 1 and (nav := done_state.navigation_reason(self)):
            note = done_state.feedback(nav)
            if note not in self.feedback:
                self.feedback.append(note)
        request_t = self.clock.now()
        self._turn_request_t = request_t
        self._step_start_t = request_t
        obs_t = max(frame.t, frame.meta.get("verified_t", frame.t))
        # feedback clock: this request includes the frames that showed earlier effects
        for t in self.timings:
            if (
                t.app_response_t is not None
                and t.feedback_t is None
                and t.extra.get("app_frame_seq", 1 << 30) <= frame.seq
            ):
                t.feedback_t = request_t
        saved_feedback = list(self.feedback)
        if self.extra_images:
            if len(self.extra_images) > 1:
                # A reply can inspect A, B, then A again. Keep each exact zoom
                # at its last position: some adapters use the last image's size.
                last = {(f.label, f.t, f.jpeg): i for i, f in enumerate(self.extra_images)}
                self.extra_images = [self.extra_images[i] for i in sorted(last.values())]
            # The number of full screenshots is only known on this turn.
            zooms = ". ".join(
                f"Image {i} shows {crop.label}" for i, crop in enumerate(self.extra_images, len(frames) + 1)
            )
            self.feedback.append(
                f"Use image {len(frames)} for screen coordinates. "
                f"Zooms from the previous turn use pixel bounds (left, top, right, bottom). {zooms}."
            )
        saved_extra = list(self.extra_images)
        cursor_px = self._cursor_px(frame)
        ocr_hint = ""
        if self.cfg.ocr_assist and sys.platform == "win32":
            from ..capture.ocr_win import SPARSE_ELEMENT_THRESHOLD, ocr_frame_hint

            if table is None or len(table) < SPARSE_ELEMENT_THRESHOLD:
                try:
                    ocr_hint = await asyncio.to_thread(
                        ocr_frame_hint, frame.jpeg, frame.width, frame.height, space=self.space
                    )
                except Exception:
                    ocr_hint = ""
        notes_target = self.notes_app() if self.app_notes else None
        app_notes_for_turn = (
            self.app_notes.for_app(notes_target, windows=resolve_platform(self.cfg.platform) == "windows")
            if self.app_notes
            else None
        )
        if self.cfg.background:
            front_app = None
        elif self.app_notes is not None and type(self).notes_app is Brain.notes_app:
            front_app = notes_target
        else:
            front_app = self.frontmost_app()
        curr_state = snapshot_turn_state(frame=frame, frontmost_app=front_app, table=table, ocr_hint=ocr_hint)
        diff_hint = ""
        if single_post_marked:
            last_x, last_y = prev_click_pts[-1]
            if self.space == "norm1000":
                disp_x = round(last_x * 1000 / max(1, frame.width))
                disp_y = round(last_y * 1000 / max(1, frame.height))
                pt_note = f"{disp_x}, {disp_y} (0-1000 grid)"
            else:
                pt_note = f"{last_x}, {last_y} px"
            screen_unchanged = prev_frame is not None and prev_frame.jpeg == frame.jpeg
            if screen_unchanged:
                diff_hint = (
                    f"Post-action calibration: the red crosshair on the screenshot marks the exact landing point "
                    f"{pt_note} of your previous click (with NO visible screen change — the click likely missed or "
                    "hit an inactive area). Adjust coordinates immediately or use inspect X Y W H to zoom in."
                )
            else:
                ran = "; ".join(prev_cmds[-4:]) if prev_cmds else "previous click"
                if len(ran) > MAX_DIFF_CMDS_CHARS:
                    ran = ran[: MAX_DIFF_CMDS_CHARS - 1].rstrip() + "…"
                diff_hint = (
                    f"Post-action calibration after ({ran}): the red crosshair on the screenshot marks the exact "
                    f"landing point {pt_note} of your previous click. If the screen change shows your request is "
                    'already complete, write done "summary" immediately; if the click missed its target, adjust '
                    "coordinates (or use inspect X Y W H to zoom in)."
                )
        elif compare_prev:
            ran = "; ".join(prev_cmds[-6:]) if prev_cmds else "previous turn"
            if len(ran) > MAX_DIFF_CMDS_CHARS:
                ran = ran[: MAX_DIFF_CMDS_CHARS - 1].rstrip() + "…"
            diff_hint = (
                f"Visual diff (2 screenshots attached): Image 1 is the screen BEFORE your previous turn ({ran}); "
                "Image 2 is the CURRENT screen AFTER those actions. Compare Image 1 vs Image 2 first: if the "
                "screen change shows your previous action already completed the user's request (for example, a "
                'new tab/window/line appeared or text changed), write done "summary" immediately instead of '
                "clicking or pressing again. Write ALL new X Y coordinates from Image 2 ONLY."
            )
            if click_marked:
                diff_hint += (
                    " The red crosshair on Image 1 marks the exact point(s) where your previous click landed — "
                    "if it missed the target button or menu item, adjust your X Y coordinates on Image 2 "
                    "(or use inspect X Y W H to zoom in)."
                )
        elif missed_click_marked:
            diff_hint = (
                "The red crosshair on Image 1 marks the exact point(s) where your previous click landed "
                "(with no visible screen change) — if it missed the target button or menu item, adjust your "
                "X Y coordinates (or use inspect X Y W H to zoom in)."
            )
        state_diff_hint = ""
        if (
            self.cfg.state_diff
            and not self.cfg.guide
            and not self.cfg.dry_run
            and self._prev_state is not None
            and (self._prev_turn_mutated or bool(prev_cmds))
        ):
            state_diff_hint = format_state_diff(self._prev_state, curr_state, frame=frame, space=self.space)
        turn_hints = list(self.hints)
        if post_think_note:
            turn_hints.append(post_think_note)
        if not self._post_frame_fresh:
            turn_hints.append(
                "IMPORTANT: the post-action screenshot could NOT be confirmed as fresh (the screen stream lagged "
                "behind your previous action). Do NOT blindly repeat a toggle or creation action (such as clicking "
                "play/pause, opening a tab/window, or pressing Enter/Space); wait 600 and re-check the screen first."
            )
            self._post_frame_fresh = True
        if self._active_plan:
            turn_hints.append(f"Active milestone plan from deliberate planner: {self._active_plan}")
        if diff_hint:
            turn_hints.append(diff_hint)
        if state_diff_hint:
            turn_hints.append(state_diff_hint)
        if ocr_hint:
            turn_hints.append(ocr_hint)
        logged_hints = [h for h in self.hints if h not in self.private_hints]
        if diff_hint:
            logged_hints.append(diff_hint)
        a = self.tasks.get(self.note_task_id) if self.note_task_id is not None else self.tasks.active()
        parts = dict(
            task=self.task,
            frame=frame,
            turn=turn,
            max_turns=self.cfg.max_turns,
            held=self.executor.held.describe(),
            confirmed=self.confirmed,
            feedback=self.feedback,
            tasks_summary=self.tasks.summary(),
            notes=self.tasks.notes(a.id) if a and a.status != "done" else [],  # notes(None) includes every task
            transcript=self.transcript,
            cursor_px=cursor_px,
            hints=turn_hints,
            dry_run=self.cfg.dry_run,
            space=self.space,
            elements=table.lines(self.space) if table else None,
            elements_truncated=bool(table and table.truncated),
            guide=self.cfg.guide,
            app_notes=app_notes_for_turn,
            frontmost_app=front_app,
        )
        context = build_context(**parts)
        # Private hints (the user's memory), per-app notes, and raw OCR screen snippets
        # reach the model for this turn only and stay out of run logs.
        logged = build_context(**{**parts, "hints": logged_hints, "app_notes": None})
        turn_feedback_snapshot = list(self.feedback)
        self.feedback = []
        images = list(frames) + self.extra_images
        self.extra_images = []
        prompt = self._build_stable_system_prompt(table)
        self._batch = planner_tools.enabled(self.provider, self.cfg.planner_tools, bool(self._route_escalate_reason))
        self._batch_stop = False
        self._turn_unrun = False
        surface = self._batch_surface() if self._batch else None
        history_cap = min(max(0, self.cfg.turn_history), 12)
        if self.cfg.rolling_memory:
            messages = self._memory.messages_with_ephemeral_user(context)
            history_turns = max(0, (len(messages) - 2) // 2)
        else:
            history_msgs: list[Message] = []
            if history_cap > 0 and self._turn_history:
                for hist_user, hist_assistant in self._turn_history[-history_cap:]:
                    history_msgs.append(Message("user", hist_user))
                    history_msgs.append(Message("assistant", hist_assistant))
            messages = [Message("system", prompt), *history_msgs, Message("user", context)]
            history_turns = len(history_msgs) // 2
        if self._batch and messages and messages[0].role == "system":
            messages = [Message("system", messages[0].content + planner_tools.INSTRUCTION), *messages[1:]]
        self.print(
            f"turn {turn}: frame #{frame.seq} age {1000 * (request_t - obs_t):.0f} ms, "
            f"{frame.width}x{frame.height}, {len(frame.jpeg) // 1024} KB -> {self.provider.name}"
        )
        self._log(
            "turn",
            turn=turn,
            frame_seq=frame.seq,
            frame_t=frame.t,
            request_t=request_t,
            context=logged,
            elements=len(table) if table else 0,
            ocr_lines=ocr_hint.count("\n") if ocr_hint else 0,
            history_turns=history_turns,
            compare_prev=compare_prev,
            single_frame_crosshair=single_post_marked,
            state_diff=bool(state_diff_hint),
        )

        self._named_lines.clear()
        parser = LineParser(
            width=frame.width,
            height=frame.height,
            space=self.space,
            elements=table if table else None,
            platform=self.cfg.platform,
            named=self.cfg.named_press and not self.cfg.guide,
        )
        queue: asyncio.Queue = asyncio.Queue()
        n_cmds = 0
        watchers: list[asyncio.Task] = []
        stream_ended = False
        self._lines_after = lambda: (
            [item[0] for item in list(queue._queue) if item is not None] if stream_ended else None
        )

        async def dispatcher() -> None:
            while True:
                item = await queue.get()
                if item is None:
                    return
                cmd, timing, assessment, plan = item
                if self._hold is not None:
                    await self._hold.wait()  # an overlapped step_done may still end the task
                if self._batch and (self._batch_stop or self._batch_surface() != surface or self._stopping()):
                    if not self._turn_unrun:
                        self.feedback.append(
                            "The remaining batch steps were skipped. Plan again from the current view."
                        )
                        self._log("batch_stopped", turn=turn, index=timing.index)
                    self._batch_stop = self._turn_unrun = True
                    continue
                if cmd.verb == NAMED_VERB:
                    await self._dispatch_named(cmd, timing, frame)
                else:
                    await self._dispatch(cmd, timing, frame, assessment, plan)
                if self._batch and (
                    self._refused_turn
                    or self._turn_unrun
                    or timing.extra.get("verdict") in ("confirm", "deny")
                    or any(timing.extra.get(k) for k in ("skipped", "repeat_skipped", "error", "read_back_stop"))
                ):
                    self._batch_stop = True
                if self.killswitch.stopped or timing.extra.get("skipped"):
                    continue  # the lines left in the queue are skipped as interrupted
                ran_ok = timing.extra.get("verdict") != "deny" and not timing.extra.get("error")
                if ran_ok:
                    self._turn_ran.append(_redacted_action(cmd))
                    if cmd.verb in ("click", "double") and "x" in cmd.args and "y" in cmd.args:
                        self._turn_click_pts.append((int(cmd.args["x"]), int(cmd.args["y"])))
                    elif cmd.verb == "el_press" and isinstance(el := cmd.args.get("element"), dict):
                        ex, ey, ew, eh = el.get("x"), el.get("y"), el.get("w"), el.get("h")
                        if all(type(v) is int for v in (ex, ey, ew, eh)) and ew > 0 and eh > 0:
                            self._turn_click_pts.append((ex + ew // 2, ey + eh // 2))
                if cmd.verb in MUTATING and ran_ok:
                    self._turn_mutated = True
                elif cmd.verb == "point" and ran_ok and self.last_point is not None and self.last_point.lines:
                    self._turn_mutated = True
                if not self.cfg.dry_run and cmd.verb in MUTATING:
                    w = asyncio.create_task(self._watch_app_response(timing))
                    watchers.append(w)
                    self._watchers.append(w)

        assessments = []
        disp_task = asyncio.create_task(dispatcher())
        replan_task = None
        replan = self.cfg.replan_check if self.cfg.replan_check is not None else not self.cfg.dry_run
        if replan and not self.cfg.guide:
            replan_task = asyncio.create_task(self._replan_watch(request_t))
        effort = self._turn_reasoning_effort(self.task or "")
        self._log("turn_reasoning", turn=turn, effort=effort or "default")
        stream = _stream_with_effort(
            self.provider,
            messages,
            images,
            self.cfg.max_tokens,
            effort,
            tools=planner_tools.TOOLS if self._batch else None,
        )
        line_start: float | None = None
        stopped = False
        text_parts: list[str] = []

        done_queued = False
        deferred = self._batch
        rejected_seen = False
        skipped = False
        # Mouse button down from an earlier turn or a `hold mouse` line queued in
        # this reply: a cut `move` would extend the drag (#1970).
        mouse_held = (
            self._held_at is not None
            or self.gate.mouse_held()
            or getattr(getattr(self.executor, "held", None), "button", None) is not None
        )

        def handle(parsed: list, now: float, ls: float | None) -> None:
            nonlocal n_cmds, done_queued, deferred, rejected_seen, skipped, mouse_held
            pt = getattr(self.provider, "timing", None)
            headers_t = _mono_to_session(self.clock, getattr(pt, "headers_at", None))
            for p in parsed:
                if done_queued:
                    # `done` ends the turn: lines the model wrote after it never run.
                    self.print(f"ignored after done: {p.raw}")
                    self._log("after_done", turn=turn, raw=p.raw)
                    continue
                if rejected_seen and not (isinstance(p, Command) and self._lets_go(p)):
                    # The lines after a rejected one were written assuming it
                    # ran: a `press return` after a refused `type` would submit
                    # half a text, a `done` would end an unfinished task.
                    # A `release` still runs so a held key is not left down (#1885).
                    skipped = True
                    self.print(f"skipped after rejected line: {p.raw}")
                    self._log("after_rejected", turn=turn, raw=p.raw)
                    self.feedback.append(f"skipped {p.raw!r}: an earlier line in your reply was rejected")
                    continue
                if isinstance(p, Rejected):
                    rejected_seen = True
                    self._turn_refused[" ".join(p.raw.split())[:120]] = str(p.reason)[:120]
                    self.print(f"rejected: {p.raw!r} ({p.reason})")
                    self.feedback.append(f"rejected {p.raw!r}: {p.reason}")
                    self._log("rejected", raw=p.raw, reason=p.reason)
                    continue
                if (
                    not n_cmds
                    and self.cfg.platform == "windows"
                    and self.cfg.app_client
                    and not self.cfg.guide
                    and not self._planned_held
                ):
                    p = windows_button_press(p, self.table)
                n_cmds += 1
                self._turn_commands = n_cmds  # a line went to the dispatcher: this turn is never planned again
                self._turn_emitted.append(p.as_written)
                self._turn_emitted_redacted.append(_redacted_action(p))
                t = ActionTiming(
                    turn=turn,
                    index=n_cmds,
                    command=p.raw,
                    frame_t=obs_t,
                    request_t=request_t,
                    headers_t=headers_t,
                    line_start_t=ls if ls is not None else now,
                    line_done_t=now,
                )
                self.print(f"cmd {turn}.{n_cmds}  {p.raw}")
                if p.verb == NAMED_VERB or deferred:
                    deferred = True
                    queue.put_nowait((p, t, None, None))
                    if p.verb in ("hold", "release") and p.args.get("key") in ("mouse", "all"):
                        mouse_held = p.verb == "hold"
                    if p.verb in ("done", "escalate"):
                        done_queued = True
                    continue
                context = f"Task: {self.task}\nRecent: {'; '.join(self.confirmed[-4:])}"
                plan = self._plan(p)
                assessment = asyncio.create_task(self.gate.assess(p, frame, context, **plan))
                assessments.append(assessment)
                queue.put_nowait((p, t, assessment, plan))
                if p.verb in ("hold", "release") and p.args.get("key") in ("mouse", "all"):
                    mouse_held = p.verb == "hold"
                if p.verb in ("done", "escalate"):
                    done_queued = True

        guard = StreamGuard()
        cut = False
        try:
            async for raw_chunk in stream:
                now = self.clock.now()
                if self.killswitch.stopped or self.interrupted.is_set():
                    stopped = True
                    break
                if self._batch and not isinstance(raw_chunk, planner_tools.Batch):
                    raise ProviderError("Expected a native planner call")
                # Each part of the reply once, in order: a repeated or
                # reordered chunk, or a retried reply, never runs a line twice.
                chunk = guard.feed(raw_chunk)
                if guard.diverged is not None:
                    self.print(f"reply not trusted: {guard.diverged}; stopping this turn")
                    self._log("stream_diverged", turn=turn, why=guard.diverged)
                    self.feedback.append(
                        "Your reply started over with different lines after some had already run. "
                        "Look at the new screenshot and plan from there."
                    )
                    stopped = True
                    break
                if not chunk:
                    continue
                text_parts.append(chunk)
                if line_start is None and chunk.strip():
                    line_start = now
                if "\n" in chunk:
                    parsed = parser.feed(chunk)
                    if self._batch and (
                        len(parsed) != chunk.count("\n")
                        or parser.buffer
                        or any(
                            not isinstance(p, Command)
                            or (p.verb == "done" and not isinstance(raw_chunk, planner_tools.Finish))
                            for p in parsed
                        )
                    ):
                        raise ProviderError("Invalid command in planner batch")
                    handle(parsed, now, line_start)
                    line_start = now if parser.buffer.strip() else None
                else:
                    parser.feed(chunk)
            else:
                if guard.missing:
                    # A gap that was never filled: the lines after it never run.
                    self.print(f"reply incomplete: {guard.missing} chunk(s) arrived after a gap that never filled")
                    self._log("stream_gap", turn=turn, waiting=guard.missing)
                    self.feedback.append("Part of your reply was lost in transit; the lines after it did not run.")
                elif guard.replay_incomplete and parser.buffer.strip():
                    # EOF belongs to the retry. It cannot finish a line left by the previous attempt (#2496).
                    cut = True
                    parser.buffer = ""
                    self._log("stream_short_replay", turn=turn)
                    self.feedback.append(
                        "Your retry ended before repeating the unfinished line. That line did not run. "
                        "Look at the new screenshot and plan from there."
                    )
                elif not guard.text.strip() and not self._stopping():
                    # A stream of role, usage, or reasoning-only events can end normally.
                    # When a reasoning model hit max_tokens inside <think>, attempt ONE
                    # bounded no-thinking rescue pass before failing (#2895).
                    pt = getattr(self.provider, "timing", None)
                    r_chars = getattr(pt, "reasoning_chars", 0) or 0
                    r_tokens = getattr(pt, "reasoning_tokens", None)
                    r_tail = str(getattr(pt, "reasoning_tail", "") or "").strip()
                    rescued_text = ""
                    if self.cfg.reasoning_rescue and r_tail:
                        # Keep strict user -> assistant -> user role alternation across all providers.
                        rescue_msgs = list(messages) + [
                            Message("assistant", f"[Completed reasoning excerpt]\n{r_tail[-2000:]}"),
                            Message(
                                "user",
                                "Output ONLY the executable Freefall command line(s) now (one per line, no prose).",
                            ),
                        ]
                        try:
                            rescued_text, _ = await _collect_stream(
                                self.provider, rescue_msgs, (), 512, "none", should_stop=self._stopping
                            )
                        except ReflectionInterrupted:
                            stopped = True
                            rescued_text = ""
                        except Exception:
                            rescued_text = ""
                    if stopped or self._stopping():
                        pass
                    elif rescued_text:
                        now_r = self.clock.now()
                        text_parts.append(rescued_text)
                        handle(parser.feed(rescued_text + "\n"), now_r, now_r)
                        handle(parser.flush(), self.clock.now(), now_r)
                        self._log("reasoning_rescue", turn=turn, chars=len(rescued_text))
                    elif r_chars > 0 or (isinstance(r_tokens, int) and r_tokens > 0):
                        spent = f"{r_tokens} reasoning tokens" if r_tokens else f"{r_chars} reasoning chars"
                        limit_note = " (hit max_tokens)" if getattr(pt, "truncated", False) else ""
                        raise ProviderError(
                            f"the planner spent {spent}{limit_note} without emitting any command lines; "
                            'try reasoning_effort = "none" or raise max_tokens'
                        )
                    else:
                        raise ProviderError("the planner returned no text")
                elif getattr(getattr(self.provider, "timing", None), "truncated", False):
                    # The reply hit the output limit mid-line: what is left in
                    # the buffer is a different command from the one the model
                    # meant (`click 640 300` -> `click 640 3`). The lines that
                    # finished still ran; the tail does not.
                    cut = True
                    tail = parser.buffer.strip()
                    parser.buffer = ""
                    self.print(f"reply cut at the token limit: dropped the unfinished line {tail!r}")
                    self._log("reply_truncated", turn=turn, tail=tail[:200])
                    if tail:
                        self.feedback.append(
                            f"Your reply was cut off at the token limit, so its last line {tail[:80]!r} did not run. "
                            "Resend that command, and keep replies shorter."
                        )
                    else:
                        self.feedback.append(
                            "Your reply was cut off at the token limit. Check the screen and continue in shorter lines."
                        )
                elif _ended_early(getattr(self.provider, "timing", None), parser, mouse_held, rejected_seen):
                    # Stream closed before stop event or stopped by content filter (#1970).
                    cut = True
                    cut_line = parser.buffer.strip()
                    parser.buffer = ""
                    self.print(f"reply ended early: {cut_line[:80]!r} did not run")
                    self._log("reply_ended_early", turn=turn, raw=cut_line)
                    if self.provider.timing.may_resend:
                        self.feedback.append(
                            f"Your reply ended before it was finished, so its last line {cut_line[:80]!r} did not run. "
                            "Resend that command if it is still needed."
                        )
                    else:
                        self.feedback.append(
                            "The model service stopped your last reply before it was finished, so its unfinished "
                            "last line did not run. Do not write that line again. Look at the new screenshot and "
                            "continue the task another way."
                        )
                else:
                    handle(parser.flush(), self.clock.now(), line_start)
            stream_ended = True
            queue.put_nowait(None)
            await disp_task
        except (asyncio.CancelledError, Exception) as exc:
            if isinstance(exc, Exception):
                # The dispatcher re-raises its own failures here too; only the
                # stream's are the model's.
                failed = disp_task.done() and not disp_task.cancelled() and disp_task.exception() is exc
                self._model_failed = not failed
                if self._model_failed and self._turn_commands == 0:
                    # Restore pre-turn feedback and zooms so a single transient
                    # retry sees the exact same turn inputs without duplicating them.
                    self.feedback = saved_feedback
                    self.extra_images = saved_extra
                detail = error_text(exc, limit=500)
                # A dispatcher failure is the computer's (Windows refusing
                # SendInput, say), not the model's: the line says which.
                label, event = ("action failed", "action_error") if failed else ("provider error", "provider_error")
                self.print(f"{label}: {detail[:300]}")
                self._log(event, error=detail)
            children = [disp_task, *assessments, *watchers]
            for child in children:
                child.cancel()
            await asyncio.gather(*children, return_exceptions=True)
            if self.cfg.rolling_memory and (self._turn_ran or isinstance(exc, asyncio.CancelledError)):
                clean_front = plain_note(front_app)[:60] if front_app else ""
                front_part = f", frontmost={clean_front}" if clean_front else ""
                clean_task = plain_note(self.task)[:160]
                hist_user_int = (
                    f"Turn {turn} of {self.cfg.max_turns} (screen {frame.width}x{frame.height}{front_part}, "
                    f"frame #{frame.seq}). Task: {clean_task}"
                )
                self._memory.commit_interrupted(self._turn_ran, user_summary=hist_user_int)
            stopped = True  # close the model stream below
            raise
        finally:
            self._lines_after = lambda: None
            if replan_task:
                replan_task.cancel()
            aclose = getattr(stream, "aclose", None)
            if stopped and aclose:
                try:
                    await aclose()
                except Exception:
                    pass
        pt = getattr(self.provider, "timing", None)
        ttft = None
        if pt is not None and pt.first_token_at is not None:
            ttft = (pt.first_token_at - pt.request_start) * 1000
        cached_tokens = getattr(pt, "cached_tokens", None)
        cache_creation_tokens = getattr(pt, "cache_creation_tokens", None)
        self._log(
            "turn_done",
            turn=turn,
            planner_model=self.provider.name,
            planner_tools=self._batch,
            escalate_reason=self._route_escalate_reason or None,
            escalate_model=self.provider.name if self._route_escalate_reason else None,
            cost_usd=getattr(pt, "cost_usd", None),
            commands=n_cmds,
            text="".join(text_parts),
            prose=parser.prose[-5:],
            ttft_ms=ttft,
            input_tokens=getattr(pt, "input_tokens", None),
            output_tokens=getattr(pt, "output_tokens", None),
            cached_tokens=cached_tokens,
            cache_read_input_tokens=cached_tokens,
            cache_creation_input_tokens=cache_creation_tokens,
            repeated_chunks=guard.repeats,
            reordered_chunks=guard.reordered,
            restarts=guard.restarts,
        )
        clean_front = plain_note(front_app)[:60] if front_app else ""
        front_part = f", frontmost={clean_front}" if clean_front else ""
        clean_task = plain_note(self.task)[:160]
        hist_user = (
            f"Turn {turn} of {self.cfg.max_turns} (screen {frame.width}x{frame.height}{front_part}, "
            f"frame #{frame.seq}). Task: {clean_task}"
        )
        if stopped or self.interrupted.is_set() or self.killswitch.stopped:
            if (self.cfg.rolling_memory or self._reflect_enabled()) and (self._turn_ran or self._turn_emitted_redacted):
                self._memory.commit_interrupted(self._turn_ran, user_summary=hist_user)
        if n_cmds > 0 and self._turn_emitted:
            self._prev_turn_frame = frame
            self._prev_turn_cmds = list(self._turn_ran)
            self._prev_turn_click_pts = list(self._turn_click_pts)
            self._prev_turn_mutated = self._turn_mutated
            self._prev_state = curr_state
            safe_actions = self._turn_ran or self._turn_emitted_redacted
            if not self._frames_held_now():
                self._recall_store.record(
                    turn=turn,
                    frame=frame,
                    actions=safe_actions,
                    feedback=turn_feedback_snapshot,
                    frontmost_app=clean_front,
                )
            if self._turn_ran:
                self._burst_actions.extend(self._turn_ran)
            if self.cfg.rolling_memory or self._reflect_enabled():
                if not (stopped or self.interrupted.is_set() or self.killswitch.stopped):
                    hist_assistant = _compact_history_lines(safe_actions)
                    if hist_assistant:
                        self._memory.append_pair(hist_user, hist_assistant, tag=f"fast_turn_{turn}")
            if not self.cfg.rolling_memory and history_cap > 0:
                hist_assistant = _compact_history_lines(self._turn_emitted_redacted)
                if hist_assistant:
                    self._turn_history.append((hist_user, hist_assistant))
                    del self._turn_history[:-history_cap]
        if n_cmds == 0 and not cut and not skipped:
            # Name the first ignored line: a model that writes a shell line or a
            # menu name every turn otherwise never learns why nothing ran.
            ignored = f" {parser.prose[0][:160]!r} is not one of the listed commands." if parser.prose else ""
            self.feedback.append("Your last reply had no valid command lines. Reply with commands only." + ignored)
            if parser.prose:
                self.print(f"model prose (ignored): {parser.prose[-1][:160]!r}")
        # App-response watchers keep running into the next turn: they only
        # fill in clocks, and the loop waits for the screen to react itself.
        # The dispatcher may have stopped after the provider's last chunk.
        return n_cmds, stopped or self.killswitch.stopped

    def _asked(self) -> bool:
        """This turn said something and did nothing else: no action, no wait,
        no pointing or inspecting, no done."""
        return "say" in self._turn_verbs and self._turn_verbs <= {"say", "note", "task"}

    def _answered_only(self) -> bool:
        """This run never acted on screen, and this turn wrote an answer card
        and finished with done (prompt.py: answer "...", then done)."""
        return (
            not self._ever_mutated
            and self._answered
            and self._turn_verbs <= {"answer", "el_answer", "say", "note", "task", "done"}
        )

    def _repeats(self, cmd: Command) -> bool:
        """Record an action line; True when it should not run: the last two
        turns ran these same actions (period-1) or alternated two turns twice
        (period-2 `A -> B -> A -> B`) and this turn is starting a third cycle."""
        i = len(self._turn_actions)
        key = _repeat_key(cmd)
        self._turn_actions.append(cmd.as_written)
        self._turn_keys.append(key)
        self._turn_action_labels.append(_redacted_action(cmd))
        a = cmd.args
        point = (
            cmd.verb in ("click", "double")
            and isinstance(a.get("x"), (int, float))
            and isinstance(a.get("y"), (int, float))
        )
        self._turn_points.append((a["x"], a["y"]) if point else None)
        self._watch_turn()
        prev_keys = self._prev_keys if len(self._prev_keys) == len(self._prev_actions) else self._prev_actions
        cur_keys = self._turn_keys if len(self._prev_keys) == len(self._prev_actions) else self._turn_actions
        if self._repeat_streak >= 1 and cur_keys == prev_keys[: i + 1]:
            return True
        if self._osc_streak >= 2 and self._osc_anchors is not None:
            expected = self._osc_anchors[self._osc_streak % 2]
            if len(cur_keys) <= len(expected) and _osc_keys_match(cur_keys, expected[: i + 1]):
                return True
        if self._cycle3_streak >= 1 and self._cycle3_anchors is not None:
            expected3 = self._cycle3_anchors[(self._cycle3_streak - 1) % 3]
            if len(cur_keys) <= len(expected3) and _osc_keys_match(cur_keys, expected3[: i + 1]):
                return True
        return False

    def _after_repeat(self, changes0: int | None, result: RunResult) -> bool:
        """After a turn: update period-1 repeat streak, period-2 oscillation
        streak, and period-3 cycle streak, warn before blocking, and stop as
        stuck if every action in this turn was skipped."""
        acts = self._turn_actions
        if not acts:
            return False  # a turn without actions (say, wait) neither repeats nor resets
        keys = self._turn_keys if len(self._turn_keys) == len(acts) else list(acts)
        labels = self._turn_action_labels if len(self._turn_action_labels) == len(acts) else list(acts)
        prev_keys = self._prev_keys if len(self._prev_keys) == len(self._prev_actions) else self._prev_actions
        # Counted, not timed: a changed frame pushed during the turn can carry
        # the same clock reading as the turn's start where the clock is coarse.
        moved = changes0 is not None and getattr(self.ring, "changes", changes0) > changes0
        if moved and keys == prev_keys and self._changed_only_elsewhere():
            moved = False
        # Repeating the exact same `open "..."` (including aliases like Edge/msedge)
        # or verbatim `type "..."` / `write "..."` turn after turn is never forward
        # progress, even when launching a window or typing duplicate characters changes pixels.
        non_repeatable = any(k.startswith(("open:", "type:", "el_type:")) for k in keys)
        if keys == prev_keys and (not moved or non_repeatable):
            self._repeat_streak += 1
        else:
            self._repeat_streak = 0
        # Period-2 oscillation (`A -> B -> A -> B`): common when two misaimed clicks
        # toggle between two views or hover/focus states while pixels slightly shift.
        if (
            self._osc_streak >= 1
            and self._osc_anchors is not None
            and not _osc_keys_match(keys, self._action_history[-1])
            and _osc_keys_match(keys, self._osc_anchors[self._osc_streak % 2])
        ):
            self._osc_streak += 1
        elif (
            len(self._action_history) >= 2
            and not _osc_keys_match(keys, self._action_history[-1])
            and _osc_keys_match(keys, self._action_history[-2])
        ):
            self._osc_streak = 1
            self._osc_anchors = (list(self._action_history[-2]), list(self._action_history[-1]))
        else:
            self._osc_streak = 0
            self._osc_anchors = None
        # Period-3 cycle (`A -> B -> C -> A -> B -> C`): common when opening a dialog,
        # clicking the wrong tab/button, and cancelling back to the start.
        if (
            self._cycle3_streak >= 1
            and self._cycle3_anchors is not None
            and _osc_keys_match(keys, self._cycle3_anchors[(self._cycle3_streak - 1) % 3])
        ):
            self._cycle3_streak += 1
        elif (
            len(self._action_history) >= 5
            and self._osc_streak == 0
            and self._repeat_streak == 0
            and _osc_keys_match(keys, self._action_history[-3])
            and _osc_keys_match(self._action_history[-1], self._action_history[-4])
            and _osc_keys_match(self._action_history[-2], self._action_history[-5])
            and len({tuple(self._action_history[-5]), tuple(self._action_history[-4]), tuple(self._action_history[-3])})
            >= 2
        ):
            self._cycle3_streak = 1
            self._cycle3_anchors = (
                list(self._action_history[-5]),
                list(self._action_history[-4]),
                list(self._action_history[-3]),
            )
        else:
            self._cycle3_streak = 0
            self._cycle3_anchors = None
        self._action_history.append(list(keys))
        self._action_labels.append(list(labels))
        del self._action_history[:-10]
        del self._action_labels[:-10]
        self._prev_actions = list(acts)
        self._prev_keys = list(keys)
        if len(self._repeat_blocked) == len(acts):
            result.status = "stuck"
            if self._cycle3_streak >= 1:
                prefix = "skipped a repeated 3-step loop: "
            elif self._osc_streak >= 2:
                prefix = "skipped a repeated alternating loop: "
            else:
                prefix = "skipped a third attempt at the same actions: "
            result.error = (prefix + "; ".join(self._repeat_blocked))[:300]
            return True
        if self._repeat_streak == 1:
            self.feedback.append(
                "You wrote exactly the same actions as last turn: " + "; ".join(labels) + ". They did not finish "
                "the task. Do something different, or say what is blocking you. The same actions again will be "
                "skipped."
            )
        elif self._osc_streak == 2:
            prev_labels = self._action_labels[-2] if len(self._action_labels) >= 2 else labels
            has_click = any(a.startswith(("click ", "double ")) for a in (*prev_labels, *labels))
            crosshair_tip = "check the red crosshair, " if has_click and self.cfg.compare_prev_frame else ""
            self.feedback.append(
                f"You are alternating between the same two actions ({'; '.join(prev_labels)} <-> "
                f"{'; '.join(labels)}) without finishing the task. Do NOT repeat those same actions again: "
                f"{crosshair_tip}pick a different target, use inspect X Y W H to zoom in, "
                "or use a keyboard shortcut. Repeating this loop again will be skipped."
            )
        elif self._cycle3_streak == 1:
            seq_str = " -> ".join("; ".join(step) for step in self._action_labels[-3:])
            self.feedback.append(
                f"You entered a 3-step repeating cycle ({seq_str}) without finishing the task. "
                "Abandon this sequence and try a completely different strategy (keyboard shortcut, menu bar, "
                "inspect X Y W H, or escalate)."
            )
        return self._recover_check(changes0, result)

    def _recover_check(self, changes0: int | None, result: RunResult) -> bool:
        """Stuck-run recovery (brain/recover.py), after the repeat guards."""
        if self.cfg.guide or self.cfg.dry_run:
            return False
        took_over = self.interrupted.is_set() and any(r.startswith("user") for r in self._interrupted_reasons())
        changed = (
            took_over or changes0 is None or getattr(self.ring, "changes", changes0) > changes0 or self._table_moved()
        )
        outcome = recover.TurnOutcome(
            acts=[k for k, _ in self._turn_recover_keys],
            verbs=[v for _, v in self._turn_recover_keys],
            changed=changed,
            not_run=set(self._turn_not_run),
            refused=dict(self._turn_refused),
            skipped_here=self._turn_recover_skips,
            front=self.frontmost_app(),
        )
        verdict = self._recover.end_turn(outcome)
        if verdict.feedback:
            self.feedback.extend(verdict.feedback)
            self._log("recover", turn=self._turn_no, told=len(verdict.feedback), dead=len(self._recover.dead))
        if verdict.stuck is None:
            return False
        result.status = "stuck"
        result.error = f"{recover.STUCK}: " + "; ".join(sorted(self._recover.dead))[:240]
        result.stuck_reason = (
            "the same lines kept being written after they changed nothing and were skipped, so the task "
            "stopped. Check the screen, then ask again in other words."
        )
        self._log("recover_stuck", turn=self._turn_no)
        return True

    def _watch_turn(self) -> None:
        """Keep the frames the ring kept since the last look (#2607)."""
        if self._turn_gap:
            return
        try:
            kept = self.ring.latest(1 << 20)
        except Exception:
            kept = []
        if not kept:
            self._turn_gap = True
            return
        first = self._turn_anchor is None
        if first:
            new = kept[-1:]
        else:
            at = next((i for i in range(len(kept) - 1, -1, -1) if kept[i] is self._turn_anchor), None)
            if at is None:
                self._turn_gap = True
                return
            new = kept[at + 1 :]
        self._turn_frames += [f for f in new if not any(f is g for g in self._turn_frames)]
        self._turn_anchor = kept[-1]
        if first:
            self._turn_acted = len(self._turn_frames)
            if len(self._turn_frames) == 2:
                self._quiet_looks = (self._quiet_looks + [(self._turn_frames[0], self._turn_frames[1])])[
                    -REPEAT_QUIET_TURNS:
                ]

    def _changed_only_elsewhere(self) -> bool:
        """True when this turn's actions were all clicks at known points and
        every frame kept after the first of them changed only where the screen
        was also seen changing on its own, away from the clicks, in an area
        smaller than replan_min_area (#2607 / #95)."""
        points = self._turn_points
        if not points or None in points:
            return False
        self._watch_turn()
        frames = self._turn_frames
        if self._turn_gap or not frames or len(frames) <= self._turn_acted:
            return False
        before = frames[0]

        def same_capture(f: Frame) -> bool:
            return (
                (f.width, f.height) == (before.width, before.height)
                and f.display == before.display
                and all(f.meta.get(k) == before.meta.get(k) for k in ("display", "scale", "region", "windows"))
            )

        if not all(same_capture(f) for f in frames):
            return False
        looks = [(a, b) for a, b in self._quiet_looks if same_capture(a) and same_capture(b)]
        if not looks:
            return False
        from io import BytesIO

        from PIL import Image, ImageChops

        def decode(f: Frame):
            with Image.open(BytesIO(f.jpeg)) as img:
                return img.convert("RGB")

        def changed(a, b):
            if a.size != b.size:
                raise ValueError("frame size")
            r, g, blue = ImageChops.difference(a, b).split()
            level = ImageChops.lighter(ImageChops.lighter(r, g), blue)
            return level.point(lambda v: 255 if v > REPEAT_CHANGE_LEVEL else 0).getbbox()

        try:
            base = decode(before)
            pending = decode(frames[self._turn_acted - 1]) if self._turn_acted > 1 else base
            own = [box for a, b in looks if (box := changed(decode(a), decode(b))) is not None]
            limit = self.cfg.replan_min_area * base.width * base.height
            own = [box for box in own if (box[2] - box[0]) * (box[3] - box[1]) < limit]
            first = changed(base, pending) if pending is not base else None
            after = [box for f in frames[self._turn_acted :] if (box := changed(pending, decode(f))) is not None]
        except Exception:
            return False
        if not own:
            return False
        sx, sy = base.width / before.width, base.height / before.height
        near = REPEAT_NEAR_PX * sx

        def at_a_click(box) -> bool:
            left, top, right, bottom = box
            return any(
                left - near <= x * sx <= right + near and top - near <= y * sy <= bottom + near for x, y in points
            )

        if first is not None and at_a_click(first):
            return False
        if first is not None and (first[2] - first[0]) * (first[3] - first[1]) >= limit:
            return False
        boxes = after + ([first] if first is not None else [])
        if not boxes:
            return True
        slack = REPEAT_AREA_SLACK_PX * sx
        for box in after:
            if at_a_click(box):
                return False
            left, top, right, bottom = box
            if not any(
                left >= ol - slack and top >= ot - slack and right <= orr + slack and bottom <= ob + slack
                for ol, ot, orr, ob in own
            ):
                return False
        left, top = min(b[0] for b in boxes), min(b[1] for b in boxes)
        right, bottom = max(b[2] for b in boxes), max(b[3] for b in boxes)
        return (right - left) * (bottom - top) < limit

    async def target_windows(self, frame: Frame) -> list | None:
        return None

    def _outside_target(self, frame: Frame, base: Frame | None, wins: list) -> bool:
        return False

    async def _replan_watch(self, request_t: float) -> None:
        """Mid-stream stale-plan detection: an unexpected screen change (not
        right after our own action) triggers a `needs_replan` question."""
        checked_seq = 0
        base = self.ring.newest()  # what the planner was shown
        front0 = self.frontmost_app()
        wins0 = await self.target_windows(base) if base is not None else None
        while True:
            await asyncio.sleep(0.1)
            f = self.ring.newest()
            if f is None or not f.changed or f.t <= request_t or f.seq <= checked_seq:
                continue
            if self._last_dispatch_t is not None and f.t - self._last_dispatch_t < 1.0:
                continue
            checked_seq = f.seq
            if self._small_change(f, base):
                continue  # a caret, a counter, the pointer: not a stale plan
            front_moved = not self.cfg.background and self.frontmost_app() != front0
            if not front_moved and wins0 is not None:
                wins = await self.target_windows(f)
                if self._named_waiting and wins is not None and sorted(wins) == sorted(wins0):
                    self._log("replan_skipped", frame_seq=f.seq, why="a named press waits for the screen to change")
                    continue
                if wins is not None and sorted(wins) == sorted(wins0) and self._outside_target(f, base, wins):
                    self._log("replan_skipped", frame_seq=f.seq, why="change outside target windows")
                    continue
            if self._already_changing(f) and await self._same_elements(f, base):
                # The area that changed was already changing (a video, a
                # ticker) and accessibility sees nothing new: the plan still
                # holds, and no frame goes to a model. A change in a new area
                # always gets its frame asked about: a dialog drawn only in
                # pixels, a window of another app or a table past its caps
                # leaves the table as it was.
                self.replans_skipped += 1
                self._log("replan_skipped", frame_seq=f.seq, why="same elements, area already changing")
                continue
            plan = "; ".join(self.confirmed[-6:]) or self.task
            answers = await self._decide(
                [dq.needs_replan()],
                text=f"Task: {self.task}\nPlan so far: {plan}",
                images=[f],
                timeout_s=self.cfg.early_done_timeout_s,
            )
            if answers and (answers[0].probability or 0) >= 0.6:
                self.print(f"needs_replan p={answers[0].probability:.2f}: stopping this turn")
                self.feedback.append("The screen changed unexpectedly; re-plan from the new screenshot.")
                self.interrupt("needs_replan")
                return

    def _already_changing(self, f: Frame, margin: int = 8) -> bool:
        """True when the area that changed in `f` lies inside an area that
        already changed on its own earlier in this task. Records the area
        either way. False for a first change anywhere, or when the client
        did not say where the frame changed."""
        rect = f.meta.get("changed_rect")
        if not (isinstance(rect, list) and len(rect) == 4 and all(isinstance(v, (int, float)) for v in rect)):
            return False
        x, y, w, h = rect
        known = any(
            x >= ax - margin and y >= ay - margin and x + w <= ax + aw + margin and y + h <= ay + ah + margin
            for ax, ay, aw, ah in self._changing_areas
        )
        if not known:
            self._changing_areas = (self._changing_areas + [list(rect)])[-16:]
        return known

    async def _same_elements(self, f: Frame, base: Frame | None) -> bool:
        """True when the accessibility table read for frame `f` is the one
        this turn planned on: the same elements, names, values, places and
        states. The client reads the tree again after every frame it sends,
        so this costs a short wait (at most 200 ms), not an upload. False
        whenever it cannot tell: no table this turn (full-screen sessions
        send none), no read for this frame yet, a window that opened or
        closed, or a frame of another size."""
        planned = self.table
        if planned is None or self.elements is None or base is None:
            return False
        if f.meta.get("windows") != base.meta.get("windows") or (f.width, f.height) != (base.width, base.height):
            return False
        now = await self.elements.wait_for(f.seq, f.width, f.height, timeout=0.2)
        if now is None or now.frame_seq < f.seq:
            return False
        return now is planned or now.table == planned.table or now.elements == planned.elements

    def _small_change(self, f: Frame, base: Frame | None = None) -> bool:
        """True when the client says only a small region changed ([] = none).

        Never small when, compared with `base`, a window appeared or closed
        (the client's window count) or the captured area changed size: a
        dialog or sheet matters however few pixels it covers."""
        if base is not None and (
            f.meta.get("windows") != base.meta.get("windows") or (f.width, f.height) != (base.width, base.height)
        ):
            return False
        rect = f.meta.get("changed_rect")
        if not isinstance(rect, list):
            return False
        if not rect:
            return True
        if len(rect) != 4:
            return False
        return rect[2] * rect[3] < self.cfg.replan_min_area * f.width * f.height

    def _act_or_wait(self, judge: settle.WaitJudge | None = None) -> settle.ActOrWait:
        def table(frame: Frame):
            return self.elements.for_frame(frame.width, frame.height) if self.elements is not None else None

        return settle.ActOrWait(
            self.ring,
            judge or self.wait_judge,
            self.clock,
            stopped=lambda: self.killswitch.stopped,
            table=table,
            other_acting=self.other_acting or (lambda: False),
        )

    def _note_wait(self, kind: str, step: settle.StepWait) -> None:
        self.last_wait = step
        self._log(
            "act_or_wait",
            step=kind,
            judge=self.wait_judge.name,
            waited_ms=round(step.waited_s * 1000),
            reason=step.reason,
            waits=step.waits[:8],
            asks=step.asks,
        )

    async def _wait_line(self, cmd: Command, frame: Frame, verdict: Verdict) -> ExecResult:
        """`wait MS`: runs in full unless every line after it is known and safe
        to end early once the screen settles (brain/settle.py)."""
        if not settle.may_end_early(self._lines_after()):
            return await self.executor.execute(cmd, frame)
        res = await self.executor.execute(Command("wait", {"ms": 0}, "wait 0", cmd.index), frame)
        res.command = cmd
        if res.error:
            return res
        cap = cmd.args["ms"] / 1000
        now = self.clock.now()
        last = self._last_dispatch_t
        since = last if last is not None and last >= self._step_start_t else now
        client_t = self._last_dispatch_client_t if since != now else None
        step = await self._act_or_wait().wait(since, client_t=client_t, **settle.wait_line_rule(cap))
        self._note_wait("wait_line", step)
        if step.reason == "stopped":
            res.error = "stopped by kill switch"
        res.posted_t = self.clock.now()
        return res

    async def _wait_semantic_line(self, cmd: Command, frame: Frame, verdict: Verdict) -> ExecResult:
        """`wait_for "text" [MS]` / `wait_gone "text" [MS]`: bounded semantic wait
        on live element tables (max 5 s)."""
        text = str(cmd.args.get("text") or "")
        ms = min(
            int(cmd.args.get("ms", int(settle.SEMANTIC_WAIT_MAX_S * 1000))),
            int(settle.SEMANTIC_WAIT_MAX_S * 1000),
        )
        cap_s = max(0.0, ms / 1000.0)
        want_present = cmd.verb == "wait_for"
        if self.elements is None:
            msg = f"{cmd.as_written} did not run: this session has no element tables for semantic waits"
            self.feedback.append(msg)
            self.interrupt("wait_timeout")
            return ExecResult(cmd, error=msg, posted_t=self.clock.now())
        since = self._last_dispatch_t
        acted = since is not None and self._turn_request_t is not None and since >= self._turn_request_t
        loop = asyncio.get_running_loop()
        t0 = loop.time()
        deadline = t0 + cap_s
        while True:
            if self._stopping():
                return ExecResult(cmd, error="stopped by kill switch", posted_t=self.clock.now())
            newest = self.ring.newest()
            table = self.elements.for_frame(newest.width, newest.height) if newest is not None else None
            fresh = (
                table is not None
                and newest is not None
                and table.frame_seq >= newest.seq
                and (not acted or shows_after(newest, since, self._last_dispatch_client_t))
            )
            if fresh:
                present = settle.table_has_text(table, text)
                if present is want_present:
                    self._log(
                        "semantic_wait",
                        verb=cmd.verb,
                        text=text[:80],
                        matched=True,
                        waited_ms=round((loop.time() - t0) * 1000),
                    )
                    return ExecResult(cmd, posted_t=self.clock.now())
            left = deadline - loop.time()
            if left <= 0:
                waited = loop.time() - t0
                detail = (
                    f"{text!r} did not appear on screen" if want_present else f"{text!r} did not disappear from screen"
                )
                msg = (
                    f"wait_timeout: {cmd.as_written} timed out after {waited:.1f} s ({detail}). "
                    "The lines after it were skipped."
                )
                self._log(
                    "semantic_wait",
                    verb=cmd.verb,
                    text=text[:80],
                    matched=False,
                    waited_ms=round(waited * 1000),
                )
                self.feedback.append(msg)
                self.interrupt("wait_timeout")
                return ExecResult(cmd, error=msg, posted_t=self.clock.now())
            seq = self.ring.seq
            await self.ring.wait_for(
                lambda f, s=seq: f.seq > s or self._stopping(), min(left, settle.SEMANTIC_WAIT_POLL_S)
            )

    async def _settle(self) -> bool:
        """Wait (bounded) until the screen shows a reaction to our last action.
        True when a click or a Return since the last settle changed nothing on
        screen (public #624): the model is told, and a done written after it
        is not taken as done.

        Once the screen reacted, act-or-wait (brain/settle.py) holds the next
        observation while a page loads or a sheet opens, at most
        settle.SETTLE_EXTRA_S past the reaction window."""
        no_change = False
        self._post_frame_fresh = True
        if not self.cfg.dry_run and self._last_dispatch_t is not None:
            rule = settle.settle_rule(self.cfg.app_response_timeout_s)
            step = await self._act_or_wait().wait(
                self._last_dispatch_t,
                client_t=self._last_dispatch_client_t,
                **rule,
            )
            self._note_wait("settle", step)
            changed = step.changed
            moved = self._moved_since_mutation(self._last_posted_client_t)
            if self._last_mutating_cmd is not None and (changed is not None or moved):
                self._no_effect = None
                self._no_effect_refusals = 0
            newest = self.ring.newest()
            if self._last_mutating_cmd is not None and self._seq_at_mutation is not None:
                if newest is None or newest.seq <= self._seq_at_mutation:
                    self._post_frame_fresh = False
                elif self._last_posted_client_t is not None:
                    cap = newest.meta.get("captured")
                    if isinstance(cap, (int, float)) and not isinstance(cap, bool) and cap < self._last_posted_client_t:
                        self._post_frame_fresh = False
            if (
                changed is None
                and not moved
                and self._last_mutating_cmd is not None
                and not await self._table_changed_since_mutation()
            ):
                cmd = self._last_mutating_cmd
                if cmd.verb == "press" and "return" in cmd.args.get("keys", []):
                    no_change = True
                    self.feedback.append(
                        f"No visible screen change after {cmd.as_written}. "
                        "In web browsers or background mode, Return may not submit the form: "
                        "try clicking the Search or Submit button or focusing the field first."
                    )
                elif cmd.verb in ("click", "double", "el_press"):
                    no_change = True
                    self.feedback.append(
                        f"No visible screen change after {cmd.as_written}. "
                        "Verify the target position or try a different control."
                    )
                elif (
                    cmd.verb == "press"
                    and not self._held_at_mutation
                    and len(cmd.args.get("keys", [])) == 1
                    and cmd.args["keys"][0] in PAGING_KEYS
                ):
                    no_change = True
                    self.feedback.append(
                        f"No visible screen change after {cmd.as_written}. "
                        "The scrollable area may not have keyboard focus or may already be at the boundary; "
                        "try scrolling, focusing the pane first, or stop and tell the user."
                    )
                elif cmd.verb == "scroll":
                    no_change = True
                    self.feedback.append(
                        f"No visible screen change after {cmd.as_written}. "
                        "The view may already be at the boundary or the pointer may not be over the scrollable area."
                    )
                if no_change:
                    self._no_effect = f"{cmd.verb} [redacted]" if "text" in cmd.args else cmd.as_written
                    self._no_effect_changes = getattr(self.ring, "changes", None)
            self._last_mutating_cmd = None
            self._held_at_mutation = frozenset()
            self._last_posted_t = None
            self._table_at_mutation = None
        return no_change

    def _moved_since_mutation(self, client_t: float | None) -> bool:
        """The ring counted a changed frame since the last click or Return.
        Counted, not timed: a coarse clock (Windows) can stamp the frame that
        shows the change with the input's own time, and a client's frame can
        arrive before the input's acknowledgement.

        With the client's post time (the same client clock as each frame's
        `captured`, as in ring.shows_after), a changed frame captured before
        the input does not count, even when it arrived after the input was
        sent; one captured at the input's own time does."""
        c0 = self._changes_at_mutation
        changes = getattr(self.ring, "changes", 0)
        if c0 is None or changes <= c0:
            return False
        if client_t is None or self._seq_at_mutation is None:
            return True
        new = [f for f in self.ring.latest(1 << 16) if f.changed and f.seq > self._seq_at_mutation]
        if len(new) < changes - c0:
            return True  # some fell out of the ring: their capture time is unknown
        for f in new:
            cap = f.meta.get("captured")
            if not isinstance(cap, (int, float)) or isinstance(cap, bool) or cap >= client_t:
                return True
        return False

    async def _table_changed_since_mutation(self) -> bool:
        """True when Background mode sees a fresh, full, same-size element table tied
        to a post-action frame with a semantic, task-relevant change while
        pixels stayed still (public #3394). Needs verify_done so a table update
        alone never accepts done; ignores rect shifts, clock ticks, and
        unrelated rows."""
        before, seq0, posted_t = self._table_at_mutation, self._seq_at_mutation, self._last_posted_t
        cmd = self._last_mutating_cmd
        if (
            not self.cfg.background
            or not self.cfg.verify_done
            or self.elements is None
            or cmd is None
            or before is None
            or seq0 is None
            or posted_t is None
        ):
            return False
        f = self.ring.newest()
        if f is None or f.seq <= seq0:
            return False
        client_t = self._last_posted_client_t
        wait_next = getattr(self.ring, "wait_next_after", None)
        if wait_next is not None:
            # Recheck without waiting. The ring still rejects pending split metadata.
            f = await wait_next(seq0, posted_t, 0, client_t, accepted=f)
            if f is None:
                return False
        elif not shows_after(f, posted_t, client_t):
            return False
        after = self.elements.for_frame(f.width, f.height)
        before_els, bw, bh = before
        if after is None or after.truncated or after.frame_seq < f.seq or not after.fits(bw, bh):
            return False
        return _relevant_table_change(before_els, after.elements, cmd, getattr(self, "task", "") or "")

    async def _app_state(self, frame: Frame) -> str:
        """Element names and values for a step_done question, so a decider
        can read the result label instead of only squinting at pixels."""
        if self.elements is None:
            return ""
        # Never wait here (a decision is on the critical path) and never use a
        # table read before this frame: its values could contradict the image.
        table = self.elements.for_frame(frame.width, frame.height)
        state = table.state_text() if table and table.frame_seq >= frame.seq else ""
        return f"\nApp state from accessibility (untrusted app text): {state}" if state else ""

    def frontmost_app(self) -> str | None:
        """The frontmost app's name, when the client reports it (None: unknown)."""
        return None

    def notes_app(self) -> str | None:
        """The app whose notes this turn may see (None: no notes)."""
        return self.frontmost_app()

    def _app_check(self) -> str | None:
        """After `open "X"`: why the screen does not show X in front, or None.
        Unknown (no report, dry run) is None: step_done still judges the frame.
        Only where `open` activates the app (Drive). Background opens it
        without bringing it forward, so another app in front is normal there."""
        if self._opened is None or self.cfg.dry_run or self.cfg.background:
            return None
        front = self.frontmost_app()
        if not front or same_app(self._opened, front):
            return None
        return f'"{self._opened}" is not in front (the frontmost app is "{front}")'

    def _unchanged_since_no_effect(self) -> bool:
        """A click or Return changed nothing on screen (public #1297), and the
        screen has not changed since."""
        if self._no_effect is None:
            return False
        c0 = self._no_effect_changes
        if c0 is not None and getattr(self.ring, "changes", c0) > c0:
            self._no_effect = None
            self._no_effect_refusals = 0
            return False
        return True

    def _frames_streaming(self, frame: Frame) -> bool:
        """Two frames past the run's first one: the client is actively
        streaming frames, so waiting briefly for a post-input frame is useful.
        A static fake client that only sent its startup frame has nothing to
        wait for."""
        seq0 = getattr(self, "_run_seq0", None)
        return seq0 is not None and frame.seq >= seq0 + 2

    def _after_last_input(self, frame: Frame | None, timed: bool | None = None) -> bool:
        """Public #2840: the frame can show the last input the client acknowledged."""
        seq0, client_t = self._input_seq, self._input_client_t
        if seq0 is None or self.cfg.dry_run:
            return True

        def _cap(f: Frame) -> float | None:
            c = f.meta.get("captured")
            return float(c) if isinstance(c, int | float) and not isinstance(c, bool) and math.isfinite(c) else None

        if timed is None:
            timed = any(_cap(f) is not None for f in self.ring.latest(1 << 16))
        if not timed:
            return True
        if frame is None or frame.seq <= seq0:
            return False
        if client_t is None:
            return True
        captured = _cap(frame)
        return captured is not None and captured >= client_t

    async def _frame_after_input(self) -> Frame | None:
        newest = self.ring.newest()
        if self._after_last_input(newest):
            return newest
        fresh = await self.ring.wait_for(lambda f: self._after_last_input(f, timed=True), done_proof.FRESH_FRAME_S)
        newest = self.ring.newest()
        return newest if self._after_last_input(newest) else fresh

    async def _second_look(self, frame: Frame, text: str, parts: list, p: float, need: str, turn: int) -> float | None:
        """The early done's second, fresher frame (done_proof.second_frame_reason)."""
        wait_next = getattr(self.ring, "wait_next_after", None)
        if wait_next is None:
            fresh = await self.ring.wait_for(
                lambda f: f.seq > frame.seq and self._shows_last_input(f), done_proof.SECOND_FRAME_S
            )
        else:
            fresh = await wait_next(
                frame.seq, self._last_dispatch_t or 0.0, done_proof.SECOND_FRAME_S, self._last_posted_client_t
            )
        if self.killswitch.stopped or self._frames_held_now():
            return None
        later = self.ring.newest()
        if later is None or later.seq == frame.seq:
            self._log("early_done_second", turn=turn, reason=need, p=p, p2=None, same_frame=True)
            return p
        if (
            fresh is None
            or later.seq < frame.seq
            or not self._shows_last_input(later)
            or not self._after_last_input(later)
        ):
            return None
        answers = await self._decide([dq.step_done(), *parts], text=text, images=[later])
        p2 = done_proof.lowest(answers) if answers else None
        self._log("early_done_second", turn=turn, reason=need, p=p, p2=p2, same_frame=False)
        if p2 is None:
            return None
        self.print(f"early step_done on a second frame p={p2:.2f} ({need})")
        return min(p, p2)

    def _shows_last_input(self, frame: Frame) -> bool:
        """The frame came after the last action line went out (no action yet:
        any frame)."""
        seq0 = self._seq_at_mutation
        if seq0 is None:
            return True
        if frame.seq <= seq0:
            return False
        captured = frame.meta.get("captured")
        client_t = self._last_posted_client_t
        if client_t is not None and isinstance(captured, int | float) and math.isfinite(captured):
            return captured > client_t
        return True

    async def _written_done_check(
        self, answer: str = "", *, play_only: bool = False, early: bool = False
    ) -> str | None:
        """Run `done_proof.written_done_check` on the run's action record and
        fresh element table; returns the contradiction reason or None."""
        rec = table_proof.record_for(self)
        if not rec.same_task(self.task or ""):
            return None
        lines = list(rec.lines)
        frame = self.ring.newest()
        if frame is None:
            return None
        if not self._shows_last_input(frame) and self._frames_streaming(frame):
            later = await self.ring.wait_for(self._shows_last_input, done_proof.WRITTEN_DONE_FRAME_S)
            if later is not None:
                frame = later
        after = await self.elements.wait_for(frame.seq, frame.width, frame.height) if self.elements else None
        rows_after = list(after.elements.values()) if after is not None and after.frame_seq >= frame.seq else None
        first = next((r.table for r in sorted(lines, key=lambda r: r.turn) if r.table is not None), None)
        rows_before = list(first.elements.values()) if first is not None else None
        if rows_after is not None and table_proof.pause_proved(self.task or "", lines, rows_after):
            return None
        try:
            if play_only:
                return done_proof.play_state(self.task or "", rows_after) if rows_after is not None else None
            return done_proof.written_done_check(self.task or "", lines, rows_after, rows_before, answer, early=early)
        except Exception as exc:
            self._log("done_sent_back_failed", error=type(exc).__name__)
            return None

    async def _still_sent_back(self) -> str | None:
        """The reason the written done was sent back with, when the newest
        table still gives it; else None."""
        if self._sent_back_why in done_proof.PLAY_STATE_REASONS or self._play_state_at_send_back:
            return await self._written_done_check(play_only=True)
        if (why := await self._written_done_check(play_only=True)) is not None:
            return why
        why = await self._written_done_check(early=True)
        return why if why == self._sent_back_why else None

    async def _early_done(self) -> float | None:
        """step_done about the whole task on the settled frame, raced against
        `table_proof` and guarded by `done_proof` and `settle.wait_questions`."""
        self._early_wait = None
        self._early_wait_frame = None
        self._early_answers = []
        if self._frames_held_now():
            return None  # the newest frame may be stale; the turn waits for a fresh one
        frame = self.ring.newest()
        if frame is None:
            return None
        stale = False
        if not self._shows_last_input(frame):
            if self._frames_streaming(frame):
                fresh = await self.ring.wait_for(self._shows_last_input, done_proof.FRESH_FRAME_S)
                if self.killswitch.stopped or self._frames_held_now():
                    return None
                if fresh is not None:
                    frame = fresh
                else:
                    stale = True
            else:
                stale = True
        if self._app_check():
            return 0.0
        if not stale and done_state.editor_save(self) == "":
            table_proof.mark(self, True)
            self._log("done_check_table", ok=True, by="editor_save")
            return table_proof.PROOF_P
        rec, turn, els, task = table_proof.record_for(self), self._turn_no, self.elements, self.task or ""
        lines = list(rec.lines)
        ok = dict(
            clean=table_proof.all_ran(self.confirmed),
            same_task=rec.same_task(task),
            decider_ok=not rec.decider_failed,
        )
        text = f"Task: {task}\nExpected effect: everything the task asks for is complete."
        text += dq.lines_that_ran_text(self.confirmed) + await self._app_state(frame)
        parts = done_proof.part_questions(task)

        async def _ask_decider():
            answers, failed = await self._decide_checked(
                [dq.step_done(), *parts] + settle.wait_questions(),
                text=text,
                images=[frame],
                timeout_s=min(DECIDE_TIMEOUT_S, self.cfg.early_done_timeout_s),
            )
            if failed:
                self._early_done_failed = True
            return answers

        proved, answers = await table_proof.race(
            _ask_decider,
            (lambda: els.wait_for(frame.seq, frame.width, frame.height)) if els is not None else None,
            lambda after: table_proof.prove(task, lines, turn, after, frame, **ok),
            lambda **kw: self._log("table_proof", turn=turn, **kw),
        )
        table_proof.mark(self, proved and not stale)
        if proved and stale:
            self._log("early_done_skipped", turn=turn, reason="no frame after the last input")
            return None
        if proved:
            self.print(f"early done: the element table shows the task's effect (p={table_proof.PROOF_P:.2f})")
            return table_proof.PROOF_P
        if not answers or answers[0].probability is None:
            return None
        k = 1 + len(parts)
        self._early_wait = settle.wait_reason(answers[k:])
        self._early_wait_frame, self._early_answers = frame, answers[k:]
        if stale:
            self._log("early_done_skipped", turn=turn, reason="no frame after the last input")
            return None
        p = done_proof.lowest(answers[:k])
        self.print(f"early step_done p={answers[0].probability:.2f} ({answers[0].latency_ms:.0f} ms)")
        threshold = self.cfg.early_done_threshold
        if p is None or threshold is None or p < threshold:
            return p
        after = els.for_frame(frame.width, frame.height) if els is not None else None
        if after is not None and after.frame_seq < frame.seq:
            after = None
        why = done_proof.contradicts(
            task,
            lines,
            after,
            spoke=self._answer_said,
            question=bool(QUESTION_TASK.search(task)),
            acting_turn=max(1, turn - 1),
        )
        if why is not None:
            self.print(f"early done not taken: {why}")
            self._log("early_done_refused", turn=turn, p=p, reason=why)
            return None
        if (need := done_proof.second_frame_reason(lines, turn - 1)) is not None:
            p = await self._second_look(frame, text, parts, p, need, turn)
        return p

    async def _verify_done(self, summary: str) -> float | None:
        # The caller settled: the done turn may have acted, judge the frame that shows it.
        if why := self._app_check():
            self.print(f"done refused: {why}")
            self._log("done_check", ok=False, reason=why)
            self.feedback.append(f"You wrote done, but {why}. Check the screen and continue, or say what went wrong.")
            return 0.0
        self._verify_held = None
        if self._frames_held_now() and (why := await self._wait_frames()) is not None:
            self.print(f"done not judged: the app is holding screen frames ({why})")
            self._verify_held = why
            return None
        frame = self.ring.newest()
        if frame is None:
            return None
        if done_state.editor_save(self) == "":
            self._log("done_check_table", ok=True, by="editor_save")
            return table_proof.PROOF_P
        rec = table_proof.record_for(self)
        if (
            self.elements is not None
            and table_proof.pause_is_whole_task(self.task or "", list(rec.lines))
            and table_proof.all_ran(self.confirmed)
            and rec.same_task(self.task or "")
            and not rec.decider_failed
        ):
            after = await self.elements.wait_for(frame.seq, frame.width, frame.height)
            if (
                after is not None
                and after.frame_seq >= frame.seq
                and table_proof.pause_proved(self.task or "", list(rec.lines), list(after.elements.values()))
            ):
                self.print(f"step_done p={table_proof.PROOF_P:.2f} (the element table: the player now offers Play)")
                self._log("done_check_table", ok=True, by="pause")
                return table_proof.PROOF_P
        if (
            self.elements is not None
            and table_proof.all_ran(self.confirmed)
            and rec.same_task(self.task or "")
            and (after := await self.elements.wait_for(frame.seq, frame.width, frame.height)) is not None
            and after.frame_seq >= frame.seq
            and table_proof.search_proved(
                self.task or "",
                list(rec.lines),
                list(after.elements.values()),
                next(
                    (list(r.table.elements.values()) for r in sorted(rec.lines, key=lambda r: r.turn) if r.table),
                    None,
                ),
            )
        ):
            self.print(f"step_done p={table_proof.PROOF_P:.2f} (the address field shows results for the search)")
            self._log("done_check_table", ok=True, by="search")
            return table_proof.PROOF_P
        answers = await self._decide(
            [dq.step_done()],
            text=f"Task: {self.task}\nExpected effect: {summary}"
            + dq.lines_that_ran_text(self.confirmed)
            + await self._app_state(frame),
            images=[frame],
        )
        if not answers or answers[0].probability is None:
            return None
        p = answers[0].probability
        self.print(f"step_done p={p:.2f} ({answers[0].backend}, {answers[0].latency_ms:.0f} ms)")
        return p

    def _interrupted_reasons(self) -> list[str]:
        """Why the pending interrupt was raised. A flag set without a reason
        (the flag's only meaning before reasons existed) is a takeover."""
        return self._interrupt_reasons or ["user input"]

    async def _after_interrupt(self, start: float) -> tuple[str, str, str | None] | None:
        """Recover from the interrupts raised since the last turn.

        Every interrupt lets go of held input, as before. A user takeover also
        waits for the user to be idle again (never past the run's deadline) and
        tells the model to re-check the screen. The brain's own stale-plan
        replan and a line the client rejected are not takeovers: no keyboard is
        in the way, and their feedback is already queued, so the next turn plans
        again at once.

        Returns the result to end the run with, or None to go on."""
        took_over = any(r.startswith("user") for r in self._interrupted_reasons())
        await self._let_go_before_exit("interrupted")
        released = self.executor.release_all()
        if released:
            self.print(f"released held input: {' '.join(e.describe() for e in released)}")
        deadline = start + self.cfg.max_seconds
        if took_over and self.user_idle is not None and self.user_idle() < TAKEOVER_IDLE_S:
            self.print(f"interrupted: waiting for the user to be idle for {TAKEOVER_IDLE_S:g} s")
            while self.user_idle() < TAKEOVER_IDLE_S and not self.killswitch.stopped:
                if self.clock.now() >= deadline:
                    # They are still using the machine, and a run may not outlive
                    # its time budget waiting for them to put the keyboard down.
                    self.interrupted.clear()
                    self._interrupt_reasons.clear()
                    return (
                        "timeout",
                        "the user took over",
                        "the run's time limit passed while waiting for the user to be idle",
                    )
                await asyncio.sleep(0.1)
        self.interrupted.clear()
        self._interrupt_reasons.clear()
        if took_over:
            # The user modified the screen directly: reset pre-action diff baselines so
            # the next turn never misattributes user edits to our earlier command.
            self._prev_turn_frame = None
            self._prev_turn_cmds = []
            self._prev_turn_click_pts = []
            self._prev_turn_mutated = False
            self._prev_state = None
            self._prev_actions = []
            self._prev_keys = []
            self._repeat_streak = 0
            self._action_history = []
            self._action_labels = []
            self._osc_anchors = None
            self._osc_streak = 0
            self._cycle3_anchors = None
            self._cycle3_streak = 0
            self._active_plan = ""
            self._escalate_reason = None
            self._post_think_frames = []
            self._burst_turns = 0
            self._burst_actions = []
            self._stuck_reflect_count = 0
            self._consecutive_escalates = 0
            self.feedback.append("The user interrupted; re-check the screen before acting.")
        return None

    # -------------------------------------------------------------------- run
    async def run(self, task: str, *, under_lock: Callable[[], None] | None = None) -> RunResult:
        """Run a task. Held keys and buttons are released however it ends,
        including a cancel (user stop, session closed) or an unexpected error.
        A run that acts holds the acting lock (safety/acting.py) throughout."""
        primary, primary_space = self.provider, self.space
        with self.acting():
            try:
                if under_lock is not None:
                    under_lock()
                return await self._run(task)
            except BaseException:
                for w in self._watchers:
                    w.cancel()
                self._watchers = []
                await self._let_go_bounded("run ended with an error or a cancel")
                released = self.executor.release_all()
                if released:
                    self.print(f"released held input: {' '.join(e.describe() for e in released)}")
                raise
            finally:
                self.provider = primary
                self.space = primary_space
                self._route_escalate_reason = ""
                self._batch = False
                self._recall_store.clear()

    def acting(self):
        """The acting lock when this brain posts real input (not Dry-run or
        Guide); AgentActing when another run holds it."""
        return acting() if not self.cfg.dry_run and not self.cfg.guide else nullcontext()

    async def _run_post_reflection(
        self,
        *,
        turn: int,
        trigger: str,
        loop_note: str,
        result: RunResult,
    ) -> str:
        """Invoke System 2 low-thinking verification & milestone planning on shared KV memory.

        Returns:
          - "done": System 2 confirmed completion (`result` populated).
          - "stop": System 2 reported a blocker or was interrupted by Esc x2 (`result` populated).
          - "continue": System 2 produced an ordered milestone plan (`self._active_plan` updated).
          - "error": reflection failed unexpectedly (caller may fall back to legacy checks).
        """
        if self._stopping():
            if self.killswitch.stopped:
                result.status = "stopped"
                result.summary = self.killswitch.reason or "stopped"
            return "stop"
        newest = self.ring.newest()
        pre_seq = newest.seq if newest is not None else 0
        stale_warning = (
            "IMPORTANT: the post-action screenshot could NOT be confirmed as fresh (the screen stream lagged "
            "behind the last action). Do NOT instruct repeating a toggle or creation action blindly."
            if not self._post_frame_fresh
            else ""
        )
        # Ensure Message 0 is initialized even if rolling_memory was disabled.
        if not self._memory.system_prompt:
            self._build_stable_system_prompt(self.table)
        self.print(f"reflecting (System 2, {self.cfg.reflect_effort}, trigger={trigger})...")
        try:
            report = await self._reflector.evaluate(
                goal=self.task or "",
                turn=turn,
                executed_actions=list(self._burst_actions[-12:]),
                memory=self._memory,
                frame=newest,
                space=self.space,
                trigger_reason=trigger,
                loop_note=loop_note,
                stale_warning=stale_warning,
                recall_bounds=self._recall_store.bounds_hint(),
                should_stop=self._stopping,
            )
            decision: ReflectionDecision = report.decision
            recall_rounds = 0
            while decision.should_continue and recall_rounds < 2:
                if self._stopping():
                    raise ReflectionInterrupted("stopped before recall round")
                req = parse_recall_directive(decision.next_action_plan)
                if req is None:
                    break
                recall_rounds += 1
                recalled = await asyncio.to_thread(self._recall_store.recall, req, max_frames=3)
                self._log(
                    "history_recalled",
                    turn=turn,
                    range=recalled.range_desc,
                    matched_turns=recalled.total_matched_turns,
                    frames=len(recalled.frames),
                )
                report = await self._reflector.evaluate_with_recall(
                    goal=self.task or "",
                    turn=turn,
                    memory=self._memory,
                    recalled=recalled,
                    recall_index=recall_rounds,
                    should_stop=self._stopping,
                )
                decision = report.decision
        except ReflectionInterrupted:
            self._escalate_reason = None
            if self.killswitch.stopped:
                result.status = "stopped"
                result.summary = self.killswitch.reason or "stopped"
                return "stop"
            # User takeover (not killswitch): let the top of `_run` handle `_after_interrupt`.
            self._done_summary = None
            return "continue"
        except Exception as exc:
            self._escalate_reason = None
            self._log("reflection_error", turn=turn, error=error_text(exc, limit=300))
            return "error"

        self._log(
            "reflection",
            turn=turn,
            trigger=trigger,
            task_completed=decision.task_completed,
            should_continue=decision.should_continue,
            rescued=report.rescued,
            elapsed_ms=round(report.elapsed_ms, 1),
            plan_preview=decision.next_action_plan[:200],
        )
        # Capture any screen changes that occurred while System 2 was thinking so System 1
        # re-grounds coordinates on the live screen immediately.
        try:
            during = [f for f in self.ring.latest(16) if f.seq > pre_seq and f.changed]
        except Exception:
            during = []
        if during:
            self._post_think_frames = during
            self._post_frame_fresh = True

        self._burst_turns = 0
        self._burst_actions.clear()
        self._escalate_reason = None

        if trigger == "done_verify" and report.parse_failed:
            # Model did not produce valid System 2 JSON on completion check: fall back
            # cleanly to step_done verification instead of looping until max_turns.
            return "error"

        if decision.task_completed:
            plan_txt = decision.next_action_plan.strip()
            if plan_txt:
                first_cmd = parse_line(plan_txt.splitlines()[0], platform=self.cfg.platform)
                if isinstance(first_cmd, Command) and first_cmd.verb == "say" and first_cmd.args.get("text"):
                    await self._emit_system2_say(first_cmd.args["text"])
            result.status = "done"
            result.summary = self._done_summary or plan_txt or "verified complete by System 2"
            return "done"
        if not decision.should_continue:
            result.status = "asked"
            result.summary = decision.next_action_plan or "paused by deliberate planner"
            return "stop"
        self._active_plan = decision.next_action_plan
        # New strategy prescribed by System 2: clear prior loop counters so System 1 can execute it.
        self._repeat_streak = 0
        self._osc_streak = 0
        self._osc_anchors = None
        self._cycle3_streak = 0
        self._cycle3_anchors = None
        self._done_summary = None
        return "continue"

    async def _emit_system2_say(self, text: str) -> None:
        """Deliver a final System 2 `say` reply cleanly (subclasses like SessionBrain can also emit to UI)."""
        self.print(f'say: "{text}"')
        self.said.append(text)

    async def _run(self, task: str) -> RunResult:
        self.task = task
        start = self.clock.now()
        if self.tasks.active() is None:
            if self.note_task_id is None:
                self.tasks.add(task, activate=True)
            else:
                # Another CLI job may have taken and released the active slot.
                self.tasks.activate(self.note_task_id)
        first = await self.ring.wait_first(timeout=5.0)
        if first is None:
            return RunResult(
                "error",
                error="no frames captured (Screen Recording permission? The Mac app also holds frames while Accessibility is off or a focused password field cannot be hidden)",
            )
        utterance = self.transcript[-1] if self.transcript else task
        await self.ground_target(utterance, self.ring.newest() or first)
        self._action_acknowledged = False
        self._task_opened = set()
        self._turn_history = []
        self._prev_turn_frame = None
        self._prev_turn_cmds = []
        self._prev_turn_click_pts = []
        self._prev_turn_mutated = False
        self._prev_state = None
        self._prev_actions = []
        self._prev_keys = []
        self._quiet_looks = []
        self._last_inspect = None
        self._inspect_streak = 0
        self._repeat_streak = 0
        self._action_history = []
        self._action_labels = []
        self._osc_anchors = None
        self._osc_streak = 0
        self._cycle3_anchors = None
        self._cycle3_streak = 0
        self._memory.clear()
        self._recall_store.clear()
        self._prompt_elements_enabled = None
        self._active_plan = ""
        self._escalate_reason = None
        self._burst_turns = 0
        self._burst_actions = []
        self._post_frame_fresh = True
        self._post_think_frames = []
        self._stuck_reflect_count = 0
        self._consecutive_escalates = 0
        table_proof.new_run(self)
        self._recover = recover.Recover(background=self.cfg.background)
        self._results_refusals = 0
        self._done_state_refusals = 0
        self._start_url = None
        self._refused_why = None
        self._done_sent_back = False
        self._sent_back_why = None
        self._play_state_at_send_back = False
        self._ad_sent_back = False
        self._ad_holds = 0
        self._answer_said = False
        self._said0 = len(self.said)
        self._confirmation_refused = False
        self._ran_action = False
        self._no_effect = None
        self._no_effect_changes = None
        self._no_effect_refusals = 0
        self._input_seq = None
        self._input_client_t = None
        self._run_seq0 = first.seq
        self._early_wait = None
        self._early_wait_frame = None
        self._early_answers = []
        self._row_redraw = None
        self._view_moved = False
        self._table_before_move = None
        self._planned_page = None
        self._return_t = None
        primary = self.provider
        route = Escalation()
        route_pending = False
        refused_done = False
        front0 = self.frontmost_app()
        route_changes0 = getattr(self.ring, "changes", None)
        early_waits = 0
        if (
            self.cfg.rolling_memory
            and not self._server_len_checked
            and hasattr(self.provider, "should_auto_detect_max_model_len")
            and self.provider.should_auto_detect_max_model_len()
            and not self.cfg.dry_run
        ):
            self._server_len_checked = True
            try:
                srv_len = await self.provider.detect_max_model_len()
                self._memory.set_server_max_model_len(srv_len)
            except Exception:
                pass
        result = RunResult("max_turns")
        turn = 0
        reread = False  # this turn was already planned again after an unreadable reply (#1060)
        blip_retried = False  # this turn was already planned again after a transient provider blip
        while turn < self.cfg.max_turns:
            if self.killswitch.stopped:
                result.status = "stopped"
                result.summary = self.killswitch.reason or "stopped"
                break
            if self.clock.now() - start > self.cfg.max_seconds:
                result.status = "timeout"
                break
            if self.interrupted.is_set():
                ended = await self._after_interrupt(start)
                if ended is not None:
                    result.status, result.summary, result.error = ended
                    break
                # Check again from the top: Esc twice (or the time limit)
                # while the user was busy ends the run here, before a new turn
                # sends the screen to the model or to the step_done check (#1585).
                continue
            if (why := await self._wait_frames()) is not None:
                if self._stopping():
                    # The wait ended on a stop or a takeover, not on the hold:
                    # the loop above reports that, not a capture error.
                    continue
                result.status, result.error = "error", f"the app stopped sending the screen: {why}"
                self.print(f"stopped: {result.error}")
                break
            turn += 1
            self._turn_no = turn
            if self.escalation_provider is not None:
                if route_pending:
                    changed = (
                        (route_changes0 is not None and getattr(self.ring, "changes", route_changes0) > route_changes0)
                        or self._table_moved()
                        or self.frontmost_app() != front0
                    )
                    route.observe(
                        changed=changed,
                        acted=bool(self._turn_actions),
                        refused=self._refused_turn or bool(self._turn_refused or self._turn_not_run) or refused_done,
                        repeated=bool(self._turn_actions and self._repeat_streak),
                        success=self._verified_action,
                    )
                    route_pending = False
                reason = route.request()
                selected = self.escalation_provider if reason else primary
                if selected is not self.provider:
                    self.provider = selected
                    self.space = coordinate_space(selected, self.cfg.coordinate_space)
                    if reason:
                        self._log(
                            "escalate_started",
                            turn=turn,
                            escalate_reason=reason,
                            escalate_model=selected.name,
                            remaining=route.remaining,
                        )
                self._route_escalate_reason = reason
                front0 = self.frontmost_app()
                route_changes0 = getattr(self.ring, "changes", None)
                self._verified_action = False
                refused_done = False
            early = None
            focus_before, pointer_before = self._focus, self._pointer_at
            feedback_before, images_before = list(self.feedback), list(self.extra_images)
            if (
                self._turn_mutated
                and not self._refused_turn  # let the planner act on the refusal before judging completion
                and not self._stroke_capped  # a drawing cut at the stroke limit is not finished
                and not (self._early_done_failed and self.elements is None)
                and not self._active_plan  # let System 1 finish System 2's active milestone plan before early_done
                and self.cfg.early_done_threshold is not None
                and self.decider is not None
                and not self.cfg.dry_run
            ):
                # Overlap: the planner starts on the same frame while step_done
                # judges it; the planner's commands wait for the answer.
                self._hold = asyncio.Event()
                early = asyncio.create_task(self._early_done())
            self._turn_mutated = False
            self._answered = False
            self._inspected = self._showed = self._refused_turn = False
            self._turn_strokes = self._stroke_points = 0
            self._stroke_capped = False
            self._turn_verbs = set()
            self._turn_recover_keys = []
            self._turn_not_run = set()
            self._turn_refused = {}
            self._turn_recover_skips = 0
            self._turn_actions, self._turn_keys, self._turn_action_labels, self._turn_points, self._repeat_blocked = (
                [],
                [],
                [],
                [],
                [],
            )
            first_turn_frame = self.ring.newest()
            self._turn_frames, self._turn_anchor, self._turn_gap = (
                [first_turn_frame] if first_turn_frame else [],
                None,
                False,
            )
            self._turn_acted = 0
            self._turn_emitted = []
            self._turn_emitted_redacted = []
            self._turn_ran = []
            self._turn_click_pts = []
            self._turn_opened = set()
            changes0 = getattr(self.ring, "changes", None)
            self._model_failed = False
            self._turn_commands = 0
            turn_task = asyncio.create_task(self._turn(turn))
            if early is not None:
                try:
                    p = await early
                except BaseException:
                    turn_task.cancel()
                    await asyncio.gather(turn_task, return_exceptions=True)
                    raise
                done = p is not None and p >= self.cfg.early_done_threshold
                if (
                    done
                    and table_proof.decided_by(self) != "table_proof"
                    and (why := done_recheck.retyped(table_proof.record_for(self).lines))
                ):
                    self.print(f"early done not taken: {why}")
                    self._log("early_done_refused", turn=turn, reason=why)
                    done = False
                if done and not self.killswitch.stopped and (why := done_state.unconfirmed(self)):
                    self.print(f"early done not taken: {why}")
                    self._log("early_done_refused", turn=turn, reason=why)
                    done = False
                if done:
                    turn_task.cancel()
                    await asyncio.gather(turn_task, return_exceptions=True)
                    self._hold = None
                    by = table_proof.decided_by(self)
                    self._log("early_done", turn=turn, p=p, by=by)
                    result.status, result.verified_p = "done", p
                    what = "the element table (table_proof)" if by == "table_proof" else f"step_done (p={p:.2f})"
                    result.summary = f"verified complete by {what} without another planner turn"
                    turn -= 1  # that planner turn was abandoned before it acted
                    break
                if self._early_wait and early_waits < settle.MAX_EARLY_WAITS and not self.killswitch.stopped:
                    # The frame this turn was planned on shows a page still
                    # loading or a sheet still opening: drop the held turn,
                    # wait for the screen, and plan this turn again.
                    turn_task.cancel()
                    await asyncio.gather(turn_task, return_exceptions=True)
                    self._hold = None
                    self._focus, self._pointer_at = focus_before, pointer_before
                    early_waits += 1
                    why_wait = self._early_wait
                    self._early_wait = None
                    self.print(f"screen not ready ({why_wait}): waiting, then planning this turn again")
                    self._log("early_wait", turn=turn, reason=why_wait)
                    judge = settle.DecisionJudge(self.decider)
                    if self._early_wait_frame is not None:
                        judge.seed(self._early_wait_frame, self._early_answers)
                    step = await self._act_or_wait(judge).wait(self.clock.now(), **settle.early_wait_rule())
                    self._note_wait("early_wait", step)
                    self.feedback = feedback_before + [f for f in self.feedback if f not in feedback_before]
                    self.extra_images = images_before + self.extra_images
                    self._turn_mutated = True
                    turn -= 1
                    continue
                early_waits = 0
                self._hold.set()
                self._hold = None
            try:
                n, stopped = await turn_task
            except Exception as exc:
                wait = blip_delay(exc) if self._model_failed else None
                if wait is not None and not blip_retried and self._turn_commands == 0 and not self.killswitch.stopped:
                    blip_retried = True
                    self.print(
                        f"transient model error ({error_text(exc, limit=200)}); retrying this turn in {wait:g} s"
                    )
                    self._log("turn_retry", turn=turn, wait_s=wait, error=error_text(exc, limit=500))
                    await self._blip_sleep(wait)
                    if self.killswitch.stopped:
                        result.status, result.summary = "stopped", self.killswitch.reason or "stopped"
                        break
                    turn -= 1  # the same turn again
                    continue
                unreadable = self._model_failed and unreadable_reply(exc)
                if unreadable and not reread and self._turn_commands == 0 and not self.killswitch.stopped:
                    # Public #1060: the model server could not read the
                    # reply (Ollama's Qwen tool-call parser) and nothing of
                    # this turn ran, so planning it once more is safe. Once
                    # per turn; a second failure ends the run below.
                    reread = True
                    self.print(f"model reply unreadable ({error_text(exc, limit=200)}); planning this turn once more")
                    self._log("turn_retry", turn=turn, error=error_text(exc, limit=500))
                    self.feedback.append(
                        "Your last reply could not be read by the model server. Answer in plain command "
                        "lines only, one per line, with no XML or tool-call markup."
                    )
                    turn -= 1  # the same turn again
                    continue
                result.status, result.error = "error", error_text(exc)
                if self._model_failed and (step := next_step(exc)):
                    tried = " after one retry" if blip_retried else ""
                    if self._action_acknowledged and (wait is not None or certificate_failure(exc)):
                        warning = "An action already ran. Check the app before repeating any steps."
                        step = warning if wait is not None else f"{warning} {step}"
                    result.error = f"{step} (the model call failed{tried}: {error_text(exc, limit=200)})"
                if unreadable and reread:
                    result.error = (
                        "the model server could not read the model's reply twice in a row, so the task "
                        f"stopped ({error_text(exc, limit=200)}). Try again, or pick another model."
                    )
                if self._model_failed:
                    result.failed_model = str(getattr(self.provider, "name", "") or "the model")[:80]
                break
            reread = False
            blip_retried = False
            route_pending = True
            result.commands += n
            if self.killswitch.stopped:  # also when a line stopped it after the stream ended
                result.status, result.summary = "stopped", self.killswitch.reason or "stopped"
                break
            if self.cfg.guide and self._showed and (self._done_summary is not None or not self._inspected):
                # Answered (or nothing more to look at): the user acts next.
                # Nothing changed on screen, so there is nothing to verify.
                # A turn whose lines were all refused gets another turn, with
                # the refusals as feedback.
                result.status = "done"
                result.summary = self._done_summary or " ".join(self.said[-2:]) or "answered"
                break
            if self._done_summary is None and self._asked():
                # The model needs the user (the prompt says: use say). Another
                # turn would only ask again on the same screen; the user
                # answers with a new request.
                result.status, result.summary = "asked", self.said[-1]
                self._log("asked", turn=turn, said=self.said[-1])
                break
            if self._done_summary is not None:
                summary = self._done_summary
                if self._answered_only():
                    # Written answer with no screen actions: nothing in the app
                    # changed, so there is nothing for step_done to verify.
                    result.status, result.summary = "done", summary
                    break
                acted = self._last_mutating_cmd is not None
                if (self.cfg.verify_done or acted) and await self._settle():
                    # The done turn's own action changed nothing on screen
                    # (public #624): that is not done, whatever the summary says.
                    self.print("done refused: the last action changed nothing on screen")
                    self._log("done_check", ok=False, reason="no visible change after the last action")
                    self.feedback.append(
                        "You wrote done, but your last action changed nothing on screen, so it did not take "
                        "effect. If the task was already complete before it, reply with done alone; "
                        "otherwise try another way."
                    )
                    if self._after_repeat(changes0, result):
                        break
                    if turn < self.cfg.max_turns:
                        if self._reflect_enabled():
                            outcome = await self._run_post_reflection(
                                turn=turn,
                                trigger="done_no_change",
                                loop_note="Fast planner wrote done, but the last action produced no visible screen change.",
                                result=result,
                            )
                            if outcome in ("done", "stop"):
                                break
                        self._done_summary = None
                        refused_done = True
                        continue
                    result.status, result.summary = "unverified", summary
                    result.error = "model said done but its last action changed nothing on screen (no turns left)"
                    break
                if (
                    self.cfg.verify_done
                    and not self.cfg.dry_run
                    and not self._done_sent_back
                    and turn < self.cfg.max_turns
                    and (why := await self._written_done_check(" ".join([summary, *self.said[self._said0 :]])))
                    is not None
                ):
                    self._done_sent_back, self._sent_back_why = True, why
                    self._play_state_at_send_back = (
                        why in done_proof.PLAY_STATE_REASONS
                        or await self._written_done_check(play_only=True) is not None
                    )
                    self._ad_sent_back = why == done_proof.AD_PLAYING
                    self.print(f"done sent back once: {why}")
                    self._log("done_sent_back", turn=turn, reason=why)
                    self.feedback.append(
                        f"You wrote done, but {why}. Finish that if the task needs it, then write done again; "
                        "if it is already done, write done again and say why."
                    )
                    self._done_summary = None
                    refused_done = True
                    continue
                if (
                    self.cfg.verify_done
                    and not self.cfg.dry_run
                    and self._sent_back_why is not None
                    and (why := await self._still_sent_back()) is not None
                ):
                    self.print(f"done refused: {why}")
                    self._log("done_check", ok=False, reason=why)
                    result.status, result.summary = "unverified", summary
                    result.error = f"model said done again after it was sent back, but {why}"
                    break
                has_post_actions = bool(self._burst_actions or self._last_mutating_cmd is not None or self.confirmed)
                explicit_reflect = (self.cfg.post_reflect or "").strip().lower() in (
                    "smart",
                    "always",
                    "on",
                    "true",
                    "1",
                )
                if self._reflect_enabled() and not self.cfg.dry_run and (has_post_actions or explicit_reflect):
                    outcome = await self._run_post_reflection(
                        turn=turn,
                        trigger="done_verify",
                        loop_note="",
                        result=result,
                    )
                    if outcome in ("done", "stop"):
                        break
                    if outcome == "continue":
                        if turn < self.cfg.max_turns:
                            continue
                        plan_note = f" ({self._active_plan[:160]})" if self._active_plan else ""
                        result.status, result.summary = "unverified", summary
                        result.error = f"model said done but System 2 rejected completion{plan_note} (no turns left)"
                        break
                    # outcome == "error": fall back cleanly to step_done verification below.
                p = await self._verify_done(summary) if self.cfg.verify_done else None
                result.verified_p = p
                if self.cfg.verify_done and not self.cfg.dry_run and p is None:
                    # The action may have succeeded. A missing verdict is no reason to repeat it.
                    result.status, result.summary = "unverified", summary
                    result.error = (
                        f"model said done but the app held the screen until the deadline ({self._verify_held}), "
                        "so it was not checked"
                        if self._verify_held
                        else "model said done but step_done returned no verdict"
                    )
                    break
                if p is not None and p < self.cfg.done_threshold:
                    # Verification already waited for the screen. Count this
                    # attempt before a retry, including a skipped last turn.
                    if not self.cfg.dry_run and self._after_repeat(changes0, result):
                        break
                    if not self.cfg.dry_run and turn < self.cfg.max_turns:
                        self.print(f"not done yet: step_done p={p:.2f} < {self.cfg.done_threshold}, continuing")
                        self.feedback.append(
                            f"Verifier thinks the task is not done yet (p={p:.2f}). Check the screen and continue."
                        )
                        self._done_summary = None
                        refused_done = True
                        continue
                    why = "dry-run: the screen never changes" if self.cfg.dry_run else "no turns left"
                    result.status = "unverified"
                    result.summary = summary
                    result.error = (
                        f"model said done but step_done p={p:.2f} < {self.cfg.done_threshold} "
                        f"(the latest screenshot does not show the claimed effect; {why})"
                    )
                    break
                if (
                    not self.killswitch.stopped
                    and self._results_refusals < done_recheck.SENT_BACK
                    and turn < self.cfg.max_turns
                    and (why := done_recheck.results_only(self.task or "", summary))
                ):
                    self._results_refusals += 1
                    self.print(f"done refused: {why}")
                    self._log("done_check", ok=False, reason=why)
                    if self._after_repeat(changes0, result):
                        break
                    self.feedback.append(done_recheck.FEEDBACK.format(why=why))
                    self._done_summary = None
                    refused_done = True
                    continue
                if not self.killswitch.stopped and (
                    why := done_state.switch_result(self) or done_state.unconfirmed(self)
                ):
                    self._done_state_refusals += 1
                    self.print(f"done refused: {why}")
                    self._log("done_check", ok=False, reason=why)
                    if self._done_state_refusals <= done_state.SENT_BACK and turn < self.cfg.max_turns:
                        if self._after_repeat(changes0, result):
                            break
                        self.feedback.append(done_state.feedback(why))
                        self._done_summary = None
                        refused_done = True
                        continue
                    result.status, result.summary = "unverified", summary
                    result.error = f"the app does not show the task done: {why}"
                    break
                result.status, result.summary = "done", summary
                break
            # Let the screen react before the next observation.
            await self._settle()
            stuck = self._after_repeat(changes0, result)
            if self._turn_mutated:
                self._burst_turns += 1
                self._consecutive_escalates = 0
                if not stuck and self._repeat_streak == 0 and self._osc_streak == 0 and self._cycle3_streak == 0:
                    self._stuck_reflect_count = 0
            can_reflect_stuck = self._reflect_enabled() and turn < self.cfg.max_turns and self._stuck_reflect_count < 2
            if stuck and not can_reflect_stuck:
                break
            if self._reflect_enabled() and turn < self.cfg.max_turns:
                reflect_trigger = ""
                reflect_loop = ""
                if self._escalate_reason:
                    self._consecutive_escalates += 1
                    if self._consecutive_escalates > 2:
                        reason = self._escalate_reason
                        self._escalate_reason = None
                        result.status = "asked"
                        result.summary = f"repeatedly escalated without progress: {reason}"
                        break
                    reflect_trigger = "escalate"
                    reflect_loop = f"Fast planner escalated explicitly: {self._escalate_reason}"
                elif stuck or self._repeat_streak >= 1 or self._osc_streak >= 2 or self._cycle3_streak >= 1:
                    if stuck:
                        self._stuck_reflect_count += 1
                    reflect_trigger = "cycle_or_stuck"
                    reflect_loop = (
                        "Fast planner repeated or cycled actions without finishing the task. "
                        "Abandon the failing sequence and choose a completely different strategy."
                    )
                elif self._burst_turns >= max(1, self.cfg.fast_burst_max_turns):
                    reflect_trigger = "burst_cap"
                    reflect_loop = (
                        f"Fast planner completed {self._burst_turns} consecutive turns without finishing. "
                        "Review overall progress and provide an updated milestone plan."
                    )
                elif self.cfg.post_reflect.strip().lower() == "always" and self._turn_mutated:
                    reflect_trigger = "always"
                if reflect_trigger:
                    if stuck:
                        result.status, result.error = "max_turns", None
                    outcome = await self._run_post_reflection(
                        turn=turn,
                        trigger=reflect_trigger,
                        loop_note=reflect_loop,
                        result=result,
                    )
                    if outcome in ("done", "stop"):
                        break
                    if outcome == "error" and stuck:
                        result.status = "stuck"
                        result.error = "repeated action loop (System 2 reflection unavailable)"
                        break
            elif stuck:
                break
            elif self._escalate_reason:
                self._escalate_reason = None
                self.feedback.append(
                    "Deliberate reflection is disabled in this mode; continue with concrete command lines."
                )
        if self.interrupted.is_set():
            # The loop ended with an interrupt still pending: no turn was left to
            # plan again. A takeover ends the run as the user stopping it; saying
            # it ran out of turns would hide what happened (and exit 0 in the CLI).
            if result.status == "max_turns" and any(r.startswith("user") for r in self._interrupted_reasons()):
                result.status, result.summary = "stopped", "the user took over"
                self._log("takeover", turns=turn)
            self.interrupted.clear()
            self._interrupt_reasons.clear()
        self._recall_store.clear()
        result.turns = turn
        # Clocks still waiting for a screen change are not worth waiting for.
        for w in self._watchers:
            w.cancel()
        await asyncio.gather(*self._watchers, return_exceptions=True)
        self._watchers = []
        await self._let_go_before_exit(f"run ended: {result.status}")
        released = self.executor.release_all()
        if released:
            self.print(f"released held input: {' '.join(e.describe() for e in released)}")
        result.timings = self.timings
        for t in self.timings:
            self._log("timing", **t.to_dict())
        self._log(
            "run_done",
            status=result.status,
            summary=result.summary,
            turns=turn,
            commands=result.commands,
            error=result.error,
        )
        return result


# Semantic element-table change matching for Background mode (#3394, #3409).
_TABLE_ROW_KEYS = ("role", "title", "label", "placeholder", "id", "value")
_TABLE_NAME_KEYS = ("title", "label", "placeholder", "help", "id")
_TABLE_WORD = re.compile(r"[^\W_]+", re.UNICODE)
_TABLE_STEP_VERBS = frozenset(
    """
    type enter write press hit click tap choose pick select open go search find look show set turn switch
    toggle check uncheck fill add create rename move change make put use sort filter scroll zoom play pause
    mark star pin save copy paste drag expand collapse view visit navigate start stop run launch
    """.split()
)
# Non-glue task words for matching a background element-table change; keeps result words.
_TABLE_NOISE_WORDS = frozenset(
    "a an the and or then also now please just into in on onto of for to from with by at it its "
    "this that these those my me i you your our there here up down open click press tap hit go "
    "show find look use make set put fill change button field box item link tab window page".split()
)
_CLOCK_TEXT = re.compile(
    r"^\s*((?:(?:mon(?:day)?|tue(?:sday)?|wed(?:nesday)?|thu(?:rsday)?|fri(?:day)?|sat(?:urday)?|sun(?:day)?)"
    r"\.?,?\s+)?)\d{1,2}:\d{2}(?::\d{2})?(?:\s*[ap]\.?m\.?)?\s*$",
    re.I,
)


def _table_words(text: Any) -> list[str]:
    return _TABLE_WORD.findall(text.casefold()) if isinstance(text, str) else []


def _table_terms(text: str) -> set[str]:
    return {w[:-1] if len(w) > 3 and w.endswith("s") else w for w in _table_words(text) if w not in _TABLE_NOISE_WORDS}


def _table_element_names(el: dict) -> list[str]:
    out = [v.strip() for k in _TABLE_NAME_KEYS if isinstance(v := el.get(k), str) and v.strip()]
    if not out and isinstance(a := el.get("ancestor"), str) and a.strip():
        out.append(a.strip())
    return out


def _relevant_table_change(before_els: dict[int, dict], after_els: dict[int, dict], cmd: Command, task: str) -> bool:
    """True when an existing named row changes value and its name matches
    the target element or its new value matches the task's outcome."""

    def row_key(el: dict) -> tuple:
        row = {key: el.get(key) for key in _TABLE_ROW_KEYS}
        for key in ("title", "label", "value"):
            text = row[key]
            if isinstance(text, str):
                row[key] = _CLOCK_TEXT.sub(r"\1:", text)
        return (*row.values(), el.get("enabled"), el.get("layer"))

    old_c = Counter(row_key(el) for el in before_els.values())
    new_c = Counter(row_key(el) for el in after_els.values())
    # Match all fields except value so a toast appearing or expiring cannot count.
    previous = {row[:5] + row[6:] for row in old_c - new_c if any(row[1:5])}
    changed = [row for row in new_c - old_c if row[:5] + row[6:] in previous]
    if isinstance(el := cmd.args.get("element"), dict):
        names = {name.casefold() for name in _table_element_names(el)}
        return any(names.intersection(name.casefold() for name in row[1:5] if name) for row in changed)
    # A result value can come from a sibling row. Match it against outcome words.
    terms = _table_terms(task) - _TABLE_STEP_VERBS
    return any(_table_terms(row[5] or "") & terms for row in changed)


def timing_table(timings: list[ActionTiming]) -> str:
    cols = ["observation", "transport", "inference", "line", "dispatch", "app_response", "feedback", "total"]
    short = ["obs", "net", "inf", "line", "disp", "app", "fb", "total"]
    head = f"{'#':>5}  {'command':<34}" + "".join(f"{s:>7}" for s in short)
    rows = [head, "-" * len(head)]
    for t in timings:
        c = t.clocks()
        cells = "".join(f"{'-' if c[k] is None else f'{c[k]:.0f}':>7}" for k in cols)
        cmd = t.command if len(t.command) <= 34 else t.command[:31] + "..."
        rows.append(f"{t.turn}.{t.index:<3}  {cmd:<34}{cells}")
    return "\n".join(rows)
