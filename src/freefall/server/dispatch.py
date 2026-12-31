"""Per-run bridge from the streaming planner to an acknowledging client."""

import base64
import math
import uuid
from contextlib import suppress
from io import BytesIO

from PIL import Image
from .. import draw
from ..act.quartz import DryRunBackend
from ..act.events import sync_held
from ..act.executor import Executor, ExecResult
from ..brain.loop import STOPPED_BEFORE_SEND, TEXT_ROLES, Brain
from ..clock import ActionTiming
from ..commands import (
    COORD_VERBS,
    ELEMENT_REF_VERBS,
    GUIDE_VERBS,
    MUTATING,
    Command,
    describe_command,
    parse_line,
    visible_controls,
)
from ..elements import _clean_text
from ..act.keys import normalize_key
from ..redact import redact
from ..safety.gate import MODIFIER_KEYS, SafetyGate, _unside, search_or_address_field
from ..tasks.routines import Recording


def target(cmd, frame):
    if cmd.verb in ELEMENT_REF_VERBS:
        el = cmd.args["element"]
        return dict(x=el["x"] + el["w"] // 2, y=el["y"] + el["h"] // 2, display=frame.meta.get("display", 0))
    if cmd.verb not in COORD_VERBS:
        return None
    a = cmd.args
    return dict(
        x=a.get("x", a.get("x1")),
        y=a.get("y", a.get("y1")),
        display=frame.meta.get("display", 0),
    )


CLIPBOARD_NOTICE = "I copied a picture to your clipboard. It replaced what you had copied before."


def crop_png(frame, a):
    """`copy X Y W H`: that region of `frame` as a base64 PNG with its size,
    clipped to the frame, or None when nothing of it is inside."""
    try:
        img = Image.open(BytesIO(frame.jpeg))
        box = (max(0, a["x"]), max(0, a["y"]), min(img.width, a["x"] + a["w"]), min(img.height, a["y"] + a["h"]))
        if box[2] - box[0] < 2 or box[3] - box[1] < 2:
            return None
        crop = img.crop(box).convert("RGB")
        buf = BytesIO()
        crop.save(buf, "PNG")
    except Exception:
        return None
    return dict(png=base64.b64encode(buf.getvalue()).decode("ascii"), width=crop.width, height=crop.height)


# Coordinate lines that post no input and read the turn's own frame (the
# brain crops inspect's zoom from it before the client runs the line): a
# screen that changed since cannot make them act on the wrong thing.
READS_ITS_FRAME = frozenset({"inspect"})


def stale(cmd, frame, latest, now):
    if cmd.verb in ELEMENT_REF_VERBS:
        return False  # the client re-reads the element itself before acting
    if cmd.verb in READS_ITS_FRAME:
        return False  # posts no input; its zoom comes from the turn's own frame (public #938)
    if cmd.verb == "copy":
        # Its picture is cut from the turn's own frame too (#2716). Unlike inspect,
        # a copy the client fails still interrupts the turn: a paste may follow.
        return False
    point = target(cmd, frame)
    if not point or latest is frame or now - frame.t <= 1.5:
        return False
    if (frame.width, frame.height, frame.meta.get("display")) != (
        latest.width,
        latest.height,
        latest.meta.get("display"),
    ):
        return True
    if frame.jpeg == latest.jpeg:
        return False
    x, y = point["x"], point["y"]
    u, v = cmd.args.get("x2", x), cmd.args.get("y2", y)
    box = (min(x, u) - 8, min(y, v) - 8, max(x, u) + 9, max(y, v) + 9)

    def pixels(f):
        with Image.open(BytesIO(f.jpeg)) as im:
            return im.crop(box).tobytes()

    return pixels(frame) != pixels(latest)


def _reported_name(name: str) -> str:
    """A client's held-key name as the gate names it: mouse_left -> mouse,
    ctrl -> control, alt -> option, win -> cmd, rightctrl -> control. A name
    normalize_key does not know stays as sent, lowercased."""
    k = name.strip().lower()
    if k.startswith("mouse"):
        return "mouse"
    return _unside(normalize_key(k) or k)


class WireGate(SafetyGate):
    def __init__(self, session, decider, mode=None):
        self.s = session
        cfg = session.cfg
        live = (mode or session.mode) != "dry-run"
        super().__init__(
            decider,
            live=live,
            confirm=self.ask,
            threshold=cfg.risk_threshold,
            timeout_s=cfg.risk_timeout_s,
            # risk_check = "off" only applies to dry runs. In background and
            # drive mode, sends, deletes, purchases, payments and credentials
            # are always risk-checked, whatever the config file says; they ask
            # first unless the user turned confirmations off in the app.
            mode=cfg.risk_check if not live else "mutating",
            confirmations=getattr(session, "confirmations", True),
            platform=getattr(session, "platform", None),
            fast_path=cfg.risk_fast_path,
        )

        self.held = session.held
        self.line = session.typed_line

    def reported_held(self) -> set[str]:
        """Keys the client says are down (client.state `held`), named as the
        gate names them (mouse_left is the mouse). The Windows and Linux
        clients send ctrl, alt and win, the gate's rules say control, option
        and cmd, so each name goes through normalize_key and loses its side
        (rightctrl is control). A report the gate cannot read counts as every
        modifier held."""
        names = self.s.state.get("held") or []
        if not isinstance(names, list) or not all(isinstance(k, str) for k in names):
            return set(MODIFIER_KEYS)
        return {_reported_name(k) for k in names}

    # The gate's own held set holds only keys it approved; the client
    # reports what is really down. After a desync (a reconnect with cmd
    # still down, the set cleared on Paused or Listening) either can miss a
    # key, so a key either one holds counts: `press delete` under a reported
    # cmd asks like `press cmd+delete`.
    def held_keys(self, held=()):
        return super().held_keys(set(held) | self.reported_held())

    def mouse_held(self, held=()):
        return super().mouse_held(set(held) | self.reported_held())

    def target_app(self):
        target = getattr(self.s, "target_app", None)
        return target if isinstance(target, str) and target.strip() else None

    async def ask(self, cmd, verdict):
        s = self.s
        key = uuid.uuid4().hex
        await s.label("Waiting for you")
        # A floor on the target names what the line lands on: `press space
        # (button "Delete selected")`, `press #2 (button "OK" in dialog ...)`.
        if verdict.reason.startswith("target is "):
            target = verdict.reason.removeprefix("target is ").split("; risk ", 1)[0]
        elif ": target is " in verdict.reason:
            target = verdict.reason.split(": target is ", 1)[1].split("; risk ", 1)[0]
        elif verdict.reason.startswith("the focused element"):
            target = verdict.reason
        else:
            target = ""
        what = visible_controls(f"{cmd.raw} ({target})" if target else describe_command(cmd))
        approved = await s.request(
            key,
            "confirm.request",
            60,
            confirm_id=key,
            cmd_id=s.cmd_id,
            summary=what + (" (held: " + ", ".join(sorted(self.held)) + ")" if self.held else ""),
            countdown_s=60,
        )
        await s.label("Working")
        return approved is True

    async def finalize(self, cmd, v):
        v = self.in_order_verdict(cmd, v)
        s = self.s
        await s.emit(
            "computer.safety.finished",
            cmd_id=s.cmd_id,
            outcome="block" if v.action == "deny" else v.action,
            risk=v.risk,
            reason=v.reason,
        )
        return await super().finalize(cmd, v)


class DryRunOnly(ValueError):
    """A scripted (fake:) planner asked to act outside dry-run."""

    MESSAGE = (
        "The Demo model is scripted and runs in dry-run only. "
        "Switch to Dry-run, or pick a real model for Background or Drive."
    )

    def __init__(self, message: str = MESSAGE):
        super().__init__(message)


# How the apps name each keyed vendor (Settings > Models).
VENDOR_NAMES = {
    "openrouter": "OpenRouter",
    "openai": "OpenAI",
    "anthropic": "Anthropic",
    "gemini": "Gemini",
    "ark": "Doubao",
    "deepseek": "DeepSeek",
    "dashscope": "Qwen",
    "doubao": "Doubao",
    "vercel": "Vercel AI Gateway",
    "typesafe": "Typesafe",
}


class MissingKey(ValueError):
    """The chosen model needs an API key that is not set (code `missing_key`).

    The message leads with "No key for <provider>." so it survives the Mac
    overlay's 40 characters. Settings > Models is in the Mac app only: a
    client that names windows or linux in session.create is told to set the
    variable and restart the brain, which reads keys when it starts (#1618)."""

    def __init__(self, vendor: str, env: str, platform: str | None = None, *, invalid: bool = False):
        self.vendor, self.env = vendor, env
        name = VENDOR_NAMES.get(vendor, vendor)
        if platform in ("windows", "linux"):
            fix = f"Set a valid {env}, then restart the brain." if invalid else f"Set {env}, then restart the brain."
        else:
            fix = (
                f"Re-enter it in Settings > Models, or fix {env}."
                if invalid
                else f"Add it in Settings > Models, or set {env}."
            )
        lead = f"Invalid key for {name}." if invalid else f"No key for {name}."
        super().__init__(f"{lead} {fix}")


SCRIPTED_VENDORS = {"fake"}


def scripted(spec: str | None) -> bool:
    """True for providers that replay a fixed script instead of looking at the screen."""
    return (spec or "").partition(":")[0].strip().lower() in SCRIPTED_VENDORS


class WireSink(Executor):
    def __init__(self, session, scripted=False, mode=None):
        super().__init__(DryRunBackend(), session.clock)
        self.s = session
        self.mode = mode
        # Set when a scripted planner drives this sink: its lines never leave dry-run.
        self.scripted = scripted
        self.clipboard_said = False
        # The brain's stop check (SessionBrain sets it): asked again after the
        # last await before a line is posted.
        self.stopping = lambda: False

    @property
    def effective_mode(self):
        return getattr(self, "mode", None) or self.s.mode

    async def execute(self, cmd, frame):
        s = self.s
        mode = self.effective_mode
        if self.scripted and not s.scripted_ok(mode):
            return ExecResult(cmd, error="dry_run_only")
        if mode == "guide" and cmd.verb not in GUIDE_VERBS:
            # The brain refuses these first; this holds even if a caller skips it.
            return ExecResult(cmd, error="guide_mode: Guide never acts")
        if cmd.verb == "say":
            await s.emit("say", text=cmd.args["text"])
        if cmd.verb == "task":
            await s.publish_tasks()
        if s.local:
            s.sent_cmd_id = s.cmd_id  # runs here, in the brain: not withdrawn
            sent_app = s.input_app() if cmd.verb == "scroll" else None
            res = await super().execute(cmd, frame)
            if cmd.verb == "scroll" and res.error is None:
                s.record_scroll(cmd.args["dx"], cmd.args["dy"], sent_app)
            return res
        s.validate_mode(mode)
        if stale(cmd, frame, s.ring.newest(), s.clock.now()):
            return ExecResult(cmd, error="stale_target")
        if cmd.verb == "inspect":
            await s.emit("ink.draw", shape="rect", params=cmd.args, color="#4285ff", ttl_ms=1200)
        item = dict(
            cmd_id=s.cmd_id,
            line=cmd.raw,
            seq=frame.seq,
            frame_seq=frame.seq,
            mode=mode,
        )
        if point := target(cmd, frame):
            item["target"] = point
        if cmd.verb == "copy":
            # The picture is cut from the frame the model looked at, so it is
            # exactly what it asked for and nothing the client did not send.
            image = crop_png(frame, cmd.args)
            if image is None:
                return ExecResult(cmd, error="bad_command: nothing to copy in that region")
            item["image"] = image
        if cmd.verb in ELEMENT_REF_VERBS:
            if cmd.args.get("table") is None:
                return ExecResult(cmd, error="no element table")
            # The client resolves #N in this table and re-reads the element.
            item["element"] = dict(table=cmd.args["table"], n=cmd.args["el"])
            if cmd.args.get("ax_only"):
                # The line took the gate's fast path: no click or keys at the
                # element's centre if AX focus fails (ax_focus_failed).
                item["ax_only"] = True
        decided = s.clock.now()
        await s.label("Working")
        if self.stopping():
            # A stop or interrupt landed while the label went out: post nothing.
            return ExecResult(cmd, error=STOPPED_BEFORE_SEND)
        s.sent_cmd_id = s.cmd_id
        # The app a scroll goes to is taken when the line is sent, not when the
        # reply arrives: the user can switch apps during the round trip.
        sent_app = s.input_app() if cmd.verb == "scroll" else None
        reply = await s.request(s.cmd_id, "computer.commands", 30, cmds=[item])
        if not reply or reply.get("ok") is not True:
            return ExecResult(cmd, error=(reply or {}).get("error") or "no acknowledgement")
        if cmd.verb in MUTATING:
            acked = s.clock.now()
            s.acted.append((acked, cmd.verb, cmd.raw))
            s.action_times.append(
                dict(
                    line=cmd.raw,
                    frame_t=frame.t,
                    decided_t=decided,
                    posted_t=client_to_session(reply.get("at"), s.ring.newest()),
                    acked_t=acked,
                )
            )
        if cmd.verb == "copy" and mode != "dry-run" and not self.clipboard_said:
            # The picture replaced whatever the user had copied: say so, once per task.
            self.clipboard_said = True
            await s.emit("say", text=CLIPBOARD_NOTICE)
        if cmd.verb == "scroll":  # "again" / "a little more" repeat it (instant.py)
            s.record_scroll(cmd.args["dx"], cmd.args["dy"], sent_app)
        at = reply.get("at")
        client_t = (
            float(at) if isinstance(at, (int, float)) and not isinstance(at, bool) and math.isfinite(at) else None
        )
        result = ExecResult(cmd, posted_t=s.clock.now(), posted_client_t=client_t)
        observed = reply.get("observed")
        if cmd.verb == "open" and mode == "drive" and isinstance(observed, dict):
            display = observed.get("opened_app")
            if isinstance(display, str) and display.isprintable() and len(display) <= 256:
                result.opened_app = display
        return result


# Client refusals the planner can work around. Nothing was posted for any of
# them, so another turn is safe. A safety denial, a failed post or anything
# unknown still stops the task, and so does every refusal in Drive mode, where
# the real pointer and keyboard are in play.
RECOVERY_HINTS = {
    "no_target_app": 'no app is receiving input yet. Write open "App name" for the app you need, or click '
    "inside one of its windows first; system-wide shortcuts such as Spotlight do not work here.",
    "open_not_found": "no app or folder has that name on this computer. Use the exact app name, or do the job "
    "in an app that is already open.",
    "off_target_app": "this session is limited to one app, so another app or a folder cannot be opened. Do the "
    "task inside the shared app, or tell the user with say what you need them to share.",
    "element_disabled": "that element is disabled right now. Look at the screenshot for what must happen first.",
    "off_target_element": "that element is not in the app you are working in. Use the elements listed this turn.",
    "background_focus": "focusing that element would bring its app to the front, which Background mode never "
    "does. Click it by its position, or type into it with type #N; if it really needs focus, say so with say "
    "and ask the user to switch to Drive mode.",
    "uia": "the UI Automation action failed because that control changed or did not accept it. Check the fresh "
    "screenshot and updated #N element list, or click its coordinates instead.",
}
_RECOVERABLE_BAD_COMMAND = (
    "element takes no text",
    "element has no",
    "not an element",
)
_ELEMENT_CAPABILITY_HINT = (
    "that element does not accept that action. Check the fresh screenshot and updated #N element list for an "
    "editable or clickable control, or click its coordinates instead."
)
MAX_RECOVERIES = 2  # refusals in a row before the task stops
FOCUS_REPORT_LAG_S = 1.2  # a client.state this long after a focus move reflects it


def _cmd_serial(cmd_id) -> int:
    """c_000000000012 -> 12; 0 for anything else (no command run yet)."""
    if isinstance(cmd_id, str) and cmd_id.startswith("c_") and cmd_id[2:].isdigit() and len(cmd_id) <= 24:
        return int(cmd_id[2:])
    return 0


def recoverable(error, mode):
    """The planner hint for a client refusal it may recover from, else None."""
    if not isinstance(error, str) or mode not in ("background", "dry-run"):
        return None
    code, _, detail = error.partition(":")
    code = code.strip()
    if hint := RECOVERY_HINTS.get(code):
        return hint
    if code == "bad_command":
        lower = detail.strip().lower()
        if any(phrase in lower for phrase in _RECOVERABLE_BAD_COMMAND):
            return _ELEMENT_CAPABILITY_HINT
    return None


def stop_reason(cmd: Command, extra: dict) -> str:
    """Plain-words reason a refused or failed line stopped the task.

    Names only `cmd.verb` and the sanitized gate reason or client error:
    never `cmd.raw`, which can hold typed text or secrets.
    """
    verb = cmd.verb
    error = extra.get("error")
    verdict = extra.get("verdict")
    reason = extra.get("reason") or ""
    if isinstance(error, str) and error.startswith("denied:"):
        reason = reason or error.removeprefix("denied:").strip()
        error = None
    if verdict == "deny" or reason:
        clean = " ".join(redact(str(reason)).split())
        if clean.endswith("(not confirmed)"):
            why = clean.removesuffix("(not confirmed)").strip()
            if why:
                return f"{verb} was not confirmed (timed out or declined: {why})"
            return f"{verb} was not confirmed (timed out or declined)"
        if clean:
            return f"{verb} denied by safety gate: {clean}"
        return f"{verb} denied by safety gate"
    if isinstance(error, str) and error.strip():
        clean = " ".join(redact(error).split())
        return f"{verb} failed: {clean}"
    return "command failed or denied"


def client_to_session(at, frame):
    """A client-clock time on the session clock, offset by the newest frame
    (its client timestamp vs when it reached the brain; on loopback the
    upload time, a few ms, is the error). None without both."""
    client_ts = frame.meta.get("client_ts") if frame is not None else None
    if not isinstance(at, (int, float)) or not isinstance(client_ts, (int, float)):
        return None
    return at + (frame.t - client_ts)


def _parse_ax_focus(f) -> dict | None:
    if not isinstance(f, dict):
        return None
    role, title, context = (_clean_text(f.get(k)) for k in ("role", "title", "context"))
    if not role:
        return None
    el = {"role": role[:64]}
    if title:
        el["title"] = title
    if context:
        el["dialog"] = context
    return el


class SessionBrain(Brain):
    recording: Recording | None = None
    _recoveries = 0
    stops_on_refused_line = False  # _dispatch below stops or recovers on each line

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        if isinstance(self.executor, WireSink):
            self.executor.stopping = self._stopping

    def frontmost_app(self):
        """The client's last report (client.state); None in Private mode when
        another app is in front, or before the first report."""
        name = self.executor.s.state.get("frontmost_app")
        return name if isinstance(name, str) else None

    def notes_app(self):
        """The target app when the session has one (input goes only there),
        else the app the client reports in front."""
        return self.executor.s.target_app or self.frontmost_app()

    def _note_focus_moved(self):
        # Kept on the session, not this brain: each task (and each Insert)
        # gets a new brain, and the client's report may predate any of them.
        super()._note_focus_moved()
        s = self.executor.s
        s.focus_moved_t = self._focus_moved_t
        s.focus_moved_serial = s.serial

    def client_focus(self):
        """The focused element of the target app (the frontmost app without
        one) from the client's last client.state `ax_focus`: {role, title,
        context?}, where context is the title and text of the dialog around
        it. Untrusted app text, read only by the safety gate.

        None when the report may predate the last line that moved focus.
        `after_cmd` names the last command the client had run when it started
        reading focus; a focus-moving line with a later id makes the report
        stale however recently it arrived (a slow read reports old focus).
        A report without `after_cmd` counts only before any line moved focus.
        Also, a report counts only once it arrived FOCUS_REPORT_LAG_S after
        that line ran."""
        s = self.executor.s
        if getattr(s, "state_t", 0.0) < getattr(s, "focus_moved_t", 0.0) + FOCUS_REPORT_LAG_S:
            return None
        f = s.state.get("ax_focus")
        if not isinstance(f, dict):
            return None
        after = _cmd_serial(f.get("after_cmd"))
        if after < getattr(s, "focus_moved_serial", 0) or after > s.serial:
            # Older than the last focus move, or naming a command this
            # session never sent (c_999999999999): not a report to trust.
            return None
        return _parse_ax_focus(f)

    def _focus_app(self) -> str | None:
        return self.frontmost_app()

    def _carried_focus_override(self, carried_el: dict, carried_app: str | None) -> list[dict] | None:
        """Re-check the client's latest `ax_focus` and frontmost app at dispatch
        time before trusting a pre-assessed line that relied on carried
        address-bar focus (#2048). Any newer state that switches apps, drops
        focus, or moves away from the carried bar fails closed immediately."""
        latest = _parse_ax_focus(self.executor.s.state.get("ax_focus"))
        if carried_app is not None and self.frontmost_app() != carried_app:
            if (
                latest is not None
                and (not search_or_address_field(latest) or latest.get("dialog"))
                and not (latest.get("role") in TEXT_ROLES and not latest.get("dialog"))
            ):
                return [latest]
            return []
        if latest == carried_el:
            return None
        if latest is None:
            return []
        if not search_or_address_field(latest) or latest.get("dialog"):
            if latest.get("role") in TEXT_ROLES and not latest.get("dialog"):
                return []
            return [latest]
        cf = self.client_focus()
        return [cf] if cf is not None else []

    async def _dispatch(self, cmd, timing, frame, assessment=None, plan=None):
        if cmd.verb == "point" or self.refuses(cmd):
            # Not sent to the client: the pointer lane returns lines, and each
            # one comes back through this method (cmd id, gate, client ack).
            # Guide mode refuses acting lines before they get a command id.
            return await Brain._dispatch(self, cmd, timing, frame, assessment, plan)
        s = self.executor.s
        if (self.interrupted.is_set() or self.killswitch.stopped) and not self._releasing:
            self._not_run(cmd)
            if assessment:
                assessment.cancel()
            return
        if self.refuses_draw(cmd, timing, assessment):
            return  # over a limit or not drawable on this client: no command id, the run goes on
        if self.skips_past_stroke_limit(cmd, timing, assessment):
            return  # past this turn's mouse-drawing limit: no command id, the run goes on next turn
        if not s.local:
            sync_held(self.executor.held, s.state.get("held", []))
        s.serial += 1
        s.cmd_id = f"c_{s.serial:012d}"
        # Where the line will act, so the overlay can fly there while the gate
        # decides (feedback only: nothing is posted before the gate allows it,
        # and a denied or stopped line never reaches the client).
        mode = self.executor.effective_mode
        preview = target(cmd, frame) if cmd.verb in MUTATING and cmd.verb != "copy" and mode != "guide" else None
        cmd_id = s.cmd_id
        if preview:
            await s.emit("computer.safety.started", cmd_id=cmd_id, target=preview, frame_seq=frame.seq)
        else:
            await s.emit("computer.safety.started", cmd_id=cmd_id)
        try:
            await super()._dispatch(cmd, timing, frame, assessment, plan)
        finally:
            if preview and s.sent_cmd_id != cmd_id:
                # It showed where it would act but never went out (blocked,
                # declined, stale target, repeat guard, stopped): the client
                # takes the overlay back instead of leaving it on that target.
                with suppress(Exception):
                    await s.emit("computer.safety.finished", cmd_id=cmd_id, withdrawn=True)
        timing.extra["cmd_id"] = s.cmd_id
        await self.report(timing)
        if timing.extra.get("repeat_skipped") or timing.extra.get("skipped"):
            # The repeat guard skipped it, or a stop landed while it was gated
            # and it was never sent: the stop or interrupt already in force
            # decides what happens next.
            return
        error = timing.extra.get("error")
        if error and (
            cmd.verb in draw.ALL_DRAW_VERBS or cmd.verb in READS_ITS_FRAME or cmd.verb in ("wait_for", "wait_gone")
        ):
            # A drawing the client could not show (over a password field, too
            # many on screen, drawing paused), an inspect the client failed, or
            # a semantic wait that timed out (already interrupted the rest of
            # the reply with feedback): the run goes on.
            return
        if error or timing.extra.get("verdict") == "deny":
            self._done_summary = None
            # A previous click may have succeeded. Its screen cannot verify the refused step.
            self._refused_turn = True
            self.interrupt("command rejected")
            if (
                error == "bad_command: element takes no text"
                and cmd.verb == "el_type"
                and s.platform == "windows"
                and mode == "background"
                and self._recoveries < MAX_RECOVERIES
            ):
                await self._replan_refused_insert(frame)
            elif error == "stale_target":
                fresh = await s.ring.wait_for(lambda f: f.seq > frame.seq, 5)
                if not fresh:
                    self.killswitch.trigger("no fresh frame")
                else:
                    if "ax.elements" in s.capabilities:
                        await s.elements.wait_for(fresh.seq, fresh.width, fresh.height, timeout=1.0)
                    self.feedback.append(
                        f"{cmd.raw} did not run (stale_target): the UI changed and element #N numbers were "
                        "refreshed; check the new screenshot and updated element list before trying again."
                    )
            elif isinstance(error, str) and error.startswith("uipi:"):
                notice = " ".join(redact(error.removeprefix("uipi:")).split())
                await s.emit("say", text=notice or "Target window runs as administrator and blocked input.")
                self.killswitch.trigger(stop_reason(cmd, timing.extra))
            elif (hint := recoverable(error, mode)) and self._recoveries < MAX_RECOVERIES:
                # The client refused the line and posted nothing: tell the
                # planner why and let it try another way on the next turn.
                self._recoveries += 1
                if error.startswith(("uia:", "bad_command:")):
                    fresh = await s.ring.wait_for(lambda f: f.seq > frame.seq, 1.0)
                    if fresh and "ax.elements" in s.capabilities:
                        await s.elements.wait_for(fresh.seq, fresh.width, fresh.height, timeout=0.5)
                self.feedback.append(f"{cmd.raw} did not run ({error.split(':')[0]}): {hint}")
            else:
                self.killswitch.trigger(stop_reason(cmd, timing.extra))
        elif cmd.verb == "note":
            await s.publish_tasks()
        elif cmd.verb in MUTATING:
            self._recoveries = 0
            if self.recording is not None and timing.extra.get("verdict") in ("allow", "confirm"):
                hit = None
                if cmd.verb in COORD_VERBS:
                    x, y = ("x1", "y1") if cmd.verb == "drag" else ("x", "y")
                    hit = self._hit(cmd.args[x], cmd.args[y])
                self.recording.acknowledge(cmd, hit)

    async def _replan_refused_insert(self, frame):
        """Windows plan_act refused this insert before SetValue. Never replay a failed write (#2400)."""
        s = self.executor.s
        self._recoveries += 1
        self.feedback.append(
            "The element took no text. Check the new screen and list for an editable field. "
            "Do not repeat the same element command."
        )
        deadline = s.clock.now() + 5
        fresh = await s.ring.wait_for(lambda f: f.seq > frame.seq, 5)
        if fresh is None:
            self.killswitch.trigger("no fresh frame")
            return
        table = await s.elements.wait_for(
            fresh.seq, fresh.width, fresh.height, timeout=max(0, deadline - s.clock.now())
        )
        latest = s.ring.newest()
        if (
            latest is not None
            and latest.seq > fresh.seq
            and (latest.width, latest.height) != (fresh.width, fresh.height)
        ):
            table = s.elements.for_frame(latest.width, latest.height)
            if table is not None and table.frame_seq == latest.seq:
                return
        elif table is not None and table.frame_seq >= fresh.seq:
            return
        self.killswitch.trigger("no fresh element list")

    async def _emit_system2_say(self, text: str) -> None:
        await super()._emit_system2_say(text)
        await self.executor.s.emit("say", text=text)

    async def report(self, timing):
        c = timing.clocks()
        await self.executor.s.emit(
            "clock.report",
            cmd_id=timing.extra["cmd_id"],
            obs=c["observation"],
            net=c["transport"],
            inf=c["inference"],
            line=c["line"],
            disp=c["dispatch"],
            app=c["app_response"],
            fb=c["feedback"],
        )

    async def report_updates(self):
        """Re-send clocks that gained app response or feedback since."""
        for t in self.timings:
            if t.app_response_t is not None and t.extra.get("reported") != (
                t.app_response_t,
                t.feedback_t,
            ):
                await self.report(t)
                t.extra["reported"] = (t.app_response_t, t.feedback_t)

    async def _turn(self, turn):
        result = await super()._turn(turn)
        await self.report_updates()
        return result

    async def run(self, task):
        result = await super().run(task)
        await self.report_updates()
        return result

    async def raw(self, lines):
        frame = self.ring.newest()
        if not frame or not lines:
            raise ValueError("need a frame and at least one command")
        table = None
        if self.elements:
            # The gate floor reads what a click lands on: prefer the table
            # read at or after this frame, else the newest that fits (#1573).
            table = await self.elements.wait_for(frame.seq, frame.width, frame.height, timeout=0.2)
            if table is None:
                table = self.elements.for_frame(frame.width, frame.height)
        commands = [
            parse_line(line, width=frame.width, height=frame.height, elements=table, platform=self.cfg.platform)
            for line in lines
        ]
        if any(not isinstance(c, Command) or "\n" in line or "\r" in line for c, line in zip(commands, lines)):
            raise ValueError("invalid command batch")
        self.task = "Direct commands"
        # The gate reads the element under a pixel click from self.table
        # (_plan), and a direct command has no task words for the offline
        # decider to score: without the table here, a click on Send scored
        # as an ordinary click and ran without asking (#1573 / #1576).
        self.table = table
        with self.acting():
            try:
                for i, cmd in enumerate(commands, 1):
                    if self.elements:
                        # A line before this one may have opened a dialog:
                        # judge the point against the newest table the
                        # client pushed, not the one the batch started with.
                        self.table = self.elements.for_frame(frame.width, frame.height)
                    t = self.clock.now()
                    await self._dispatch(cmd, ActionTiming(1, i, cmd.raw, frame.t, t, t, t, t), frame)
                    last = self.timings[-1].extra
                    if self.interrupted.is_set() or last["verdict"] == "deny" and not last.get("soft"):
                        break
            finally:
                self.table = None
                # MCP act, Live act and Insert end here, and the caller then goes
                # back to Listening: never leave the mouse button down.
                await self._let_go_bounded("direct commands ended")
        return self.confirmed

    async def _release_after_stalled_move(self):
        """The move back stalled: send `release mouse` without waiting for
        its acknowledgement. The client runs lines in order, so the button
        goes up after the move, where it went down."""
        s = self.executor.s
        frame = self.ring.newest()
        if s.local or frame is None:
            return
        s.serial += 1
        s.cmd_id = f"c_{s.serial:012d}"
        item = dict(
            cmd_id=s.cmd_id,
            line="release mouse",
            seq=frame.seq,
            frame_seq=frame.seq,
            mode=self.executor.effective_mode,
        )
        await s.emit("computer.commands", cmds=[item])
