"""_settle and the frame that beats the acknowledgement (docs/perf.md, "Two-tier safety check").

A client's next frame can reach the brain before the acknowledgement of the
input it shows. That frame differs from the one before, the next one does
not, and a settle that only counts frames arriving after the acknowledgement
waited its whole timeout. Frames now say when they were captured (meta
`captured`, the client clock, like the ack's `at`): one captured after the
input counts however early it arrives, one captured before never counts.

No TCP, model or OS input: real WebSocket frames against a fake planner.
"""

import asyncio
import json
import time
from io import BytesIO

import pytest
from PIL import Image

from brain_host import as_brain_host
from freefall.act.executor import ExecResult
from freefall.capture.ring import FrameRing, shows_after
from freefall.decide.fake import FakeDecider
from freefall.elements import ElementStore
from freefall.providers.fake import FakeProvider
from freefall.server.session import HEADER
from freefall.types import Frame
from test_server import client, send, until

TIMEOUT = 1.5


def jpeg(color):
    buf = BytesIO()
    Image.new("RGB", (128, 96), color).save(buf, "JPEG")
    return buf.getvalue()


async def frame(ws, seq, ts, color, captured=None):
    await ws.send(HEADER.pack(1, ts, seq) + jpeg(color))
    extra = {} if captured is None else {"captured": captured}
    await send(ws, "media.frame.meta", seq=seq, display=7, **extra)


async def settled(ws):
    """The done was judged: the task ended done, or (the click changed
    nothing, so the done was refused, public #624) the next turn's commands
    came because no post-input frame arrived to judge early_done."""
    async with asyncio.timeout(3 * TIMEOUT):
        while True:
            event = json.loads(await ws.recv())
            data = event["data"]
            if event["type"] == "computer.commands" or (
                event["type"] == "task.updated" and data.get("state") == "done"
            ):
                return event["type"]


def click_then_done(monkeypatch):
    class Planner(FakeProvider):
        async def stream(self, *a, **kw):
            for line in ("click 10 10", 'done "clicked"'):
                yield line + "\n"

    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: Planner())
    monkeypatch.setattr(
        "freefall.server.session.get_decider",
        lambda *_: FakeDecider({"step_done": 0.95, "risk": 0, "needs_replan": 0.05}),
    )


def run_click(monkeypatch, before_ack, after_ack):
    """Seconds from the click's acknowledgement to the task's end.
    `before_ack` / `after_ack`: frames (seq, ts, color, captured) sent around
    the ack, whose `at` is 1.5 on the client clock."""
    as_brain_host(monkeypatch, "macos")
    click_then_done(monkeypatch)
    # The planner spec below needs a key to pass the session's missing-key
    # check; click_then_done stands in for the model, so nothing is sent.
    monkeypatch.setenv("OPENROUTER_API_KEY", "test-key")

    async def go():
        async with client("background", platform="macos") as (ws, s):
            s.cfg.provider = "openrouter:test/planner"
            s.cfg.app_response_timeout_s = TIMEOUT
            await send(ws, "input.text.append", text="click the button")
            c = (await until(ws, "computer.commands"))["cmds"][0]
            assert c["line"] == "click 10 10"
            for f in before_ack:
                await frame(ws, *f)
            await asyncio.sleep(0.05)  # those frames are in the ring before the ack
            await send(ws, "computer.command.results", results=[dict(cmd_id=c["cmd_id"], at=1.5, ok=True)])
            acked = time.monotonic()
            # Even a frame sent after the ack can be read before the brain's
            # dispatch resumes and stamps the ack time: let the ack land first.
            await asyncio.sleep(0.05)
            for f in after_ack:
                await frame(ws, *f)
            done = (await until(ws, "computer.commands"))["cmds"][0]
            assert done["line"] == 'done "clicked"'
            await send(ws, "computer.command.results", results=[dict(cmd_id=done["cmd_id"], at=3.5, ok=True)])
            await settled(ws)
            return time.monotonic() - acked

    return asyncio.run(go())


def test_heartbeat_before_ack_settles_at_once(monkeypatch):
    # The heartbeat shows the click's result (captured at 1.9, after the input
    # at 1.5) but arrives before the ack; the next frame is identical, so it
    # is not marked changed. Before the fix _settle waited all of TIMEOUT.
    elapsed = run_click(
        monkeypatch,
        before_ack=[(18, 2.0, "black", 1.9)],
        after_ack=[(19, 3.0, "black", 2.9)],
    )
    assert elapsed < TIMEOUT / 2


def test_frame_captured_before_the_input_never_settles(monkeypatch):
    # Changed and arriving after the ack, but captured (1.4) before the input
    # was posted (1.5): it cannot show the click, so _settle keeps waiting.
    elapsed = run_click(monkeypatch, before_ack=[], after_ack=[(18, 1.45, "black", 1.4)])
    assert elapsed >= TIMEOUT


def test_older_client_without_captured_keeps_the_ack_rule(monkeypatch):
    # No `captured`: only frames arriving after the ack count, as before.
    early = run_click(monkeypatch, before_ack=[(18, 2.0, "black")], after_ack=[(19, 3.0, "black")])
    assert early >= TIMEOUT
    late = run_click(monkeypatch, before_ack=[], after_ack=[(18, 2.0, "black")])
    assert late < TIMEOUT / 2


def test_shows_after_rules():
    def f(t, captured=None, client_ts=None):
        meta = {}
        if captured is not None:
            meta["captured"] = captured
        if client_ts is not None:
            meta["client_ts"] = client_ts
        return Frame(b"", 1, 1, t, meta=meta)

    ack_t, at = 10.0, 1.5
    assert shows_after(f(9.9, captured=1.6), ack_t, at)  # beat the ack, captured after the input
    assert not shows_after(f(10.5, captured=1.4), ack_t, at)  # late, but captured before the input
    assert shows_after(f(10.5), ack_t, at) and not shows_after(f(9.9), ack_t, at)  # no `captured`
    assert not shows_after(f(9.9, captured=1.6), ack_t, None)  # no `at`: the ack rule
    assert not shows_after(f(9.9, captured=True), ack_t, at)  # not a time
    # Public #2082: provably early envelope timestamp rejects before meta arrives;
    # coarse-clock equality (`client_ts == client_t`) stays allowed.
    assert not shows_after(f(10.5, client_ts=1.45), ack_t, at)
    assert shows_after(f(10.5, client_ts=1.5), ack_t, at)
    assert shows_after(f(10.5, client_ts=1.75), ack_t, at)
    assert shows_after(f(10.5, captured=float("nan")), ack_t, at)


def test_late_metadata_past_meta_grace_never_accepts_pre_input_frame():
    async def go():
        ring = FrameRing(4)
        # Earlier frame established that this client sends split metadata.
        ring.push(Frame(b"", 1, 1, 9.0, changed=False, meta={"client_ts": 1.0, "meta_received": True}))
        # Frame with a later envelope (1.75) whose `captured` (1.4) arrives
        # 150 ms later (past META_GRACE_S = 50 ms) must still be rejected (#2082).
        late = ring.push(Frame(b"", 1, 1, 10.5, changed=True, meta={"client_ts": 1.75}))

        async def send_late_meta():
            await asyncio.sleep(0.15)
            late.meta.update(captured=1.4, meta_received=True)
            ring.notify()

        task = asyncio.create_task(send_late_meta())
        assert await ring.wait_change_after(10.0, 0.25, client_t=1.5) is None
        await task

        # Early envelope (1.45 < 1.5) is rejected even on a ring with no prior meta.
        ring2 = FrameRing(4)
        ring2.push(Frame(b"", 1, 1, 10.5, changed=True, meta={"client_ts": 1.45}))
        assert await ring2.wait_change_after(10.0, 0.12, client_t=1.5) is None

    asyncio.run(go())


def test_ring_waits_by_capture_time():
    async def go():
        ring = FrameRing(4)
        ring.push(Frame(b"", 1, 1, 9.9, changed=True, meta={"captured": 1.6}))
        f = await ring.wait_change_after(10.0, 0.05, client_t=1.5)
        assert f is not None and f.seq == 1
        assert await ring.wait_change_after(10.0, 0.05) is None

    asyncio.run(go())


def click_then_done_brain(captured):
    """A brain whose `click; done` gets one changed frame while the click is
    in flight: it reaches the ring before the ack (session time earlier than
    the ack's), with `captured` on the client clock; the client posted the
    click at 1.5 on that clock. Returns the run's result and the planner."""
    from test_brain import _live

    brain, provider, _, _ = _live(
        ['click 746 519\ndone "submitted"\n', 'done "already submitted"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    run = brain.executor.execute

    async def execute(cmd, frame):
        res = await run(cmd, frame)
        if cmd.verb == "click":
            arrived = brain.clock.now()
            brain.ring.push(Frame(b"\xff\xd8moved", 1280, 831, arrived, meta={"captured": captured}))
            res.posted_client_t, res.posted_t = 1.5, arrived + 0.05  # the ack lands after the frame
        return res

    brain.executor.execute = execute
    return asyncio.run(brain.run("submit the form")), provider


def test_frame_captured_after_the_click_but_before_the_ack_is_a_change_for_done():
    # #231 refuses a done whose click changed nothing. The frame that shows the
    # click beat the ack, so it is not after the ack on the session clock; on
    # the client clock (captured 1.6 vs posted 1.5, as _settle judges it) it is.
    result, provider = click_then_done_brain(captured=1.6)
    assert result.status == "done" and result.summary == "submitted" and len(provider.calls) == 1


def test_frame_captured_at_the_clicks_own_time_is_a_change_for_done():
    # A coarse client clock can stamp the change with the post time itself.
    result, provider = click_then_done_brain(captured=1.5)
    assert result.status == "done" and result.summary == "submitted" and len(provider.calls) == 1


def test_frame_captured_before_the_click_is_no_change_for_done():
    # Changed and arriving while the click was in flight, but captured (1.4)
    # before the click was posted (1.5): it cannot show the click, so the done
    # is refused and the model is told, as for a click that changed nothing.
    result, provider = click_then_done_brain(captured=1.4)
    assert len(provider.calls) == 2, result
    assert "No visible screen change after click 746 519" in provider.calls[1]["messages"][1].content
    assert result.status == "done" and result.summary == "already submitted"


def click_then_failed_type_brain(captured, failed_at):
    """#263: `click; type; done`, where the click succeeds (posted at 1.5 on
    the client clock) and the type is posted and then fails, its ack carrying
    `failed_at` (None: no `at`, as a client error reply has). The click's one
    changed frame, captured at `captured`, reaches the ring while the type is
    in flight. Returns the run's result and the planner."""
    from test_brain import _live

    brain, provider, _, _ = _live(
        ['click 746 519\ntype "cats"\ndone "submitted"\n', 'done "already submitted"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    brain.stops_on_refused_line = False  # as the server's brain, which recovers per line
    run = brain.executor.execute

    async def execute(cmd, frame):
        if cmd.verb == "type":
            arrived = brain.clock.now()
            brain.ring.push(Frame(b"\xff\xd8moved", 1280, 831, arrived, meta={"captured": captured}))
            return ExecResult(cmd, posted_t=arrived + 0.05, posted_client_t=failed_at, error="type failed")
        res = await run(cmd, frame)
        if cmd.verb == "click":
            res.posted_client_t = 1.5
        return res

    brain.executor.execute = execute
    return asyncio.run(brain.run("submit the form")), provider


def test_a_later_failed_command_does_not_hide_the_clicks_change():
    # Captured at 1.7: after the click (1.5), before the failed type's post
    # (2.0). Before #263 the failed type's time replaced the click's, so this
    # frame did not count and the click was reported as no change.
    result, provider = click_then_failed_type_brain(captured=1.7, failed_at=2.0)
    assert result.status == "done" and result.summary == "submitted" and len(provider.calls) == 1


def test_a_frame_captured_before_the_click_is_still_no_change_after_a_later_failure():
    # Captured at 1.4, before the click (1.5). The failed type's ack has no
    # `at`; before #263 that dropped the click's post time, so any counted
    # change passed, this one included.
    result, provider = click_then_failed_type_brain(captured=1.4, failed_at=None)
    assert len(provider.calls) == 2, result
    assert "No visible screen change after click 746 519" in provider.calls[1]["messages"][1].content
    assert result.status == "done" and result.summary == "already submitted"


def test_session_drops_a_captured_time_after_the_frame_ts(monkeypatch):
    async def go():
        async with client("background", platform="macos") as (ws, s):
            await frame(ws, 18, 2.0, "black", captured=2.5)  # later than its own ts: not trusted
            await frame(ws, 19, 3.0, "white", captured=2.9)
            await asyncio.sleep(0.1)
            return {f.seq: f.meta.get("captured") for f in s.ring.latest(4)}

    seen = asyncio.run(go())
    assert seen[18] is None and seen[19] == 2.9


def test_capture_time_that_arrives_after_the_frame_wakes_a_waiting_settle(monkeypatch):
    # Readers wake on a push, not a timer. The frame's pixels land first and
    # only its later metadata places it after the input, so that metadata
    # must wake the reader too, or it would wait for the next frame.
    async def go():
        async with client("background", platform="macos") as (ws, s):
            await ws.send(HEADER.pack(1, 2.0, 18) + jpeg("black"))
            await until_frame(s, 18)
            waiter = asyncio.create_task(s.ring.wait_change_after(1e9, 5, client_t=1.5))
            await asyncio.sleep(0.05)
            assert not waiter.done()
            start = time.monotonic()
            await send(ws, "media.frame.meta", seq=18, display=7, captured=1.9)
            found = await asyncio.wait_for(waiter, 5)
            return found and found.seq, time.monotonic() - start

    seq, took = asyncio.run(go())
    assert seq == 18 and took < 1


async def until_frame(s, seq):
    for _ in range(200):
        if any(f.seq == seq for f in s.ring.latest(4)):
            return
        await asyncio.sleep(0.01)
    raise AssertionError(f"frame {seq} never reached the ring")


def click_with_table_change(
    script,
    *,
    verb="click",
    task="open search results",
    background=True,
    decider=None,
    step_done=0.9,
    verify_done=True,
    max_turns=6,
    baseline=True,
    before_els=None,
    before_truncated=False,
    after_els=None,
    after_truncated=False,
    after_value="3 results",
    after_seq=2,
    after_size=(1280, 831),
    push_frame=True,
    captured=1.6,
    meta=None,
    saw_meta=False,
    posted_client_t=1.5,
    extra_frame_after=False,
    failed_followup=False,
):
    """Background action whose frame pixels do not change while an element
    table update arrives before the acknowledgement (public #3394)."""
    from test_brain import DISPLAY, _live
    from test_elements import RESULT, payload

    decider = decider or FakeDecider({"risk": 0, "step_done": step_done})
    brain, planner, _, _ = _live(
        script,
        decider=decider,
        early_done_threshold=None,
        background=background,
        verify_done=verify_done,
        max_turns=max_turns,
    )

    async def approve(_cmd, _verdict):
        return True

    if verb in ("press", "el_press"):
        brain.gate.confirm = approve
    if failed_followup:
        brain.stops_on_refused_line = False
    if saw_meta:
        brain.ring.newest().meta["meta_received"] = True
        brain.ring.notify()
    brain.elements = ElementStore()
    size = (1280, 831)
    if baseline:
        brain.elements.receive(dict(payload(*(before_els or (RESULT,)), seq=1, size=size), truncated=before_truncated))
    original = brain.executor.execute

    async def execute(cmd, frame):
        if failed_followup and cmd.verb == "type":
            return ExecResult(cmd, posted_t=brain.clock.now() + 0.1, posted_client_t=None, error="type failed")
        # The local executor cannot press element IDs. Simulate the client's ack.
        res = ExecResult(cmd) if cmd.verb == "el_press" else await original(cmd, frame)
        if cmd.verb == verb:
            assert res.error is None
            t = brain.clock.now()
            if push_frame:
                fmeta = dict(meta) if meta is not None else ({"captured": captured} if captured is not None else {})
                ft = t + 0.1 if meta is not None else t
                brain.ring.push(Frame(frame.jpeg, *size, ft, display=DISPLAY, changed=False, meta=fmeta))
            rows = after_els if after_els is not None else (dict(RESULT, value=after_value),)
            if after_els is not None or after_value is not None:
                brain.elements.receive(
                    dict(payload(*rows, table="t2", seq=after_seq, size=after_size), truncated=after_truncated)
                )
            if extra_frame_after:
                brain.ring.push(
                    Frame(frame.jpeg, *size, t + 0.01, display=DISPLAY, changed=False, meta={"captured": 1.7})
                )
            res.posted_client_t, res.posted_t = posted_client_t, t + 0.05
        return res

    brain.executor.execute = execute
    return asyncio.run(brain.run(task)), planner, decider


def test_background_table_change_before_ack_lets_verifier_decide():
    result, planner, decider = click_with_table_change(['click 746 519\ndone "opened"\n', 'done "already open"\n'])
    assert result.status == "done" and result.summary == "opened" and len(planner.calls) == 1
    assert any("3 results" in call.get("text", "") for call in decider.calls if call.get("questions") == ["step_done"])


@pytest.mark.parametrize("appears", [False, True], ids=["disappears", "appears"])
@pytest.mark.parametrize(
    ("line", "verb"),
    [
        ("click 746 519", "click"),
        ("press return", "press"),
        ("press cmd+return", "press"),
        ("press #2", "el_press"),
        ("press #3", "el_press"),
    ],
)
def test_background_unrelated_toast_stays_refused(monkeypatch, appears, line, verb):
    from test_elements import RESULT, SEARCH, SEND

    as_brain_host(monkeypatch, "macos")
    sending = line in ("press cmd+return", "press #3")
    rows = (RESULT, SEND if sending else SEARCH)
    toast = dict(RESULT, n=9, id="toast", value="Invoice sent" if sending else "Previous results cleared", y=120)
    result, planner, _ = click_with_table_change(
        [f'{line}\ndone "opened"\n', 'done "already open"\n'],
        verb=verb,
        task="send the invoice" if sending else "open search results",
        before_els=rows if appears else (*rows, toast),
        after_els=(*rows, toast) if appears else rows,
    )
    assert len(planner.calls) == 2 and result.status == "done" and result.summary == "already open"
    assert f"No visible screen change after {line}" in planner.calls[1]["messages"][1].content


@pytest.mark.parametrize(("line", "verb"), [("click 746 519", "click"), ("press #2", "el_press")])
@pytest.mark.parametrize("prefix", ["", "Search history "])
def test_background_unrelated_search_history_change_stays_refused(monkeypatch, line, verb, prefix):
    from test_elements import RESULT, SEARCH

    as_brain_host(monkeypatch, "macos")
    history = dict(RESULT, n=9, id="search-history", title="Search history", value=f"{prefix}2", y=120)
    result, planner, _ = click_with_table_change(
        [f'{line}\ndone "opened"\n', 'done "already open"\n'],
        verb=verb,
        before_els=(RESULT, SEARCH, history),
        after_els=(RESULT, SEARCH, dict(history, value=f"{prefix}3")),
    )
    assert len(planner.calls) == 2 and result.status == "done" and result.summary == "already open"
    assert f"No visible screen change after {line}" in planner.calls[1]["messages"][1].content


@pytest.mark.parametrize(("line", "verb"), [("press return", "press"), ("press #2", "el_press")])
def test_background_press_with_related_value_change_lets_verifier_decide(monkeypatch, line, verb):
    from test_elements import RESULT, SEARCH

    as_brain_host(monkeypatch, "macos")
    rows = (SEARCH, RESULT)
    updated = (
        (dict(SEARCH, value="submitted"), RESULT) if verb == "el_press" else (SEARCH, dict(RESULT, value="3 results"))
    )
    result, planner, decider = click_with_table_change(
        [f'{line}\ndone "opened"\n', 'done "already open"\n'],
        verb=verb,
        before_els=rows,
        after_els=updated,
    )
    assert result.status == "done" and result.summary == "opened" and len(planner.calls) == 1
    value = "submitted" if verb == "el_press" else "3 results"
    assert any(value in call.get("text", "") for call in decider.calls if call.get("questions") == ["step_done"])


def test_background_table_change_with_legacy_jpeg_lets_verifier_decide():
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        meta={},  # arrived after the ack, with no split metadata on this stream
    )
    assert result.status == "done" and result.summary == "opened" and len(planner.calls) == 1


def test_background_table_change_does_not_bypass_step_verifier():
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "confirmed"\n'],
        step_done=0.2,
        max_turns=2,
    )
    assert len(planner.calls) == 2 and result.status == "unverified"
    fb = planner.calls[1]["messages"][1].content
    assert "Verifier thinks the task is not done yet" in fb
    assert "No visible screen change" not in fb and "did not take effect" not in fb


def test_background_table_change_with_missing_verdict_is_unverified():
    class MissingVerdict(FakeDecider):
        async def decide(self, questions, *, text="", images=(), state=None):
            if any(q.name == "step_done" for q in questions):
                return []
            return await super().decide(questions, text=text, images=images, state=state)

    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n'],
        decider=MissingVerdict({"risk": 0}),
    )
    assert result.status == "unverified" and len(planner.calls) == 1


def test_background_table_change_stays_refused_without_verify_done():
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        verify_done=False,
    )
    assert len(planner.calls) == 2
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content
    assert result.status == "done" and result.summary == "already open"


@pytest.mark.parametrize(
    "kwargs",
    [
        dict(background=False),  # Drive mode stays unchanged (Background only)
        dict(after_value="No search yet"),  # identical elements under a new table id
        dict(after_seq=1),  # table older than the post-action frame
        dict(captured=1.4),  # frame captured before the click
        dict(captured=1.5),  # shows_after requires captured > posted_client_t
        dict(captured=True),  # invalid non-numeric capture time
        dict(meta={"client_ts": 1.4}),  # envelope earlier than the click
        dict(meta={}, saw_meta=True),  # split-meta client whose metadata has not arrived yet
        dict(baseline=False),  # no baseline table before dispatch
        dict(after_size=(640, 480)),  # table size differs from frame size
        dict(push_frame=False),  # no post-action frame arrived
        dict(extra_frame_after=True),  # newer frame arrived with no table update
    ],
)
def test_background_unproven_table_stays_refused(kwargs):
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        **kwargs,
    )
    assert len(planner.calls) == 2
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content
    assert result.status == "done" and result.summary == "already open"


@pytest.mark.parametrize("before_truncated", [False, True], ids=["truncated-after", "truncated-before"])
def test_background_truncated_table_stays_refused(before_truncated):
    from test_elements import FIELD, RESULT

    full, capped = (FIELD, RESULT), (FIELD,)
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        before_els=capped if before_truncated else full,
        after_els=full if before_truncated else capped,
        before_truncated=before_truncated,
        after_truncated=not before_truncated,
    )
    assert len(planner.calls) == 2 and result.summary == "already open"
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content


@pytest.mark.parametrize("field", ["value", "title", "label"])
def test_background_weekday_clock_tick_stays_refused(field):
    clock = dict(n=9, role="AXStaticText", id="clock", x=900, y=6, w=60, h=14)
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        task="check the clock",
        before_els=(dict(clock, **{field: "Fri 12:04 PM"}),),
        after_els=(dict(clock, **{field: "Fri 12:05 PM"}),),
    )
    assert len(planner.calls) == 2 and result.summary == "already open"
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content


def test_background_rect_shift_and_unrelated_clock_row_stay_refused():
    from test_elements import RESULT

    clock0 = dict(n=9, role="AXStaticText", value="12:04", id="clock", x=900, y=6, w=60, h=14)
    clock1 = dict(clock0, value="12:05")
    # 1 px rect shift only: semantic rows are identical, so done is refused.
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        after_els=(dict(RESULT, x=RESULT["x"] + 1),),
    )
    assert len(planner.calls) == 2 and result.summary == "already open"
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content

    # Unrelated clock row updates while the result row stays unchanged: refused.
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        before_els=(RESULT, clock0),
        after_els=(RESULT, clock1),
    )
    assert len(planner.calls) == 2 and result.summary == "already open"
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content

    # Clock value tick is ignored even when the task mentions the clock.
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        task="check the clock",
        before_els=(RESULT, clock0),
        after_els=(RESULT, clock1),
    )
    assert len(planner.calls) == 2 and result.summary == "already open"
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content

    # Unrelated non-clock row update (unread badge) stays refused too.
    badge0 = dict(n=10, role="AXStaticText", value="5 unread", id="unread", x=820, y=6, w=70, h=14)
    badge1 = dict(badge0, value="6 unread")
    result, planner, _ = click_with_table_change(
        ['click 746 519\ndone "opened"\n', 'done "already open"\n'],
        before_els=(RESULT, badge0),
        after_els=(RESULT, badge1),
    )
    assert len(planner.calls) == 2 and result.summary == "already open"
    assert "No visible screen change after click 746 519" in planner.calls[1]["messages"][1].content


def test_background_table_change_after_failed_followup():
    result, planner, _ = click_with_table_change(
        ['click 746 519\ntype "cats"\ndone "opened"\n', 'done "already open"\n'],
        failed_followup=True,
    )
    assert result.status == "done" and result.summary == "opened" and len(planner.calls) == 1


def test_background_table_change_suppresses_no_change_on_non_done_turn():
    result, planner, _ = click_with_table_change(["click 746 519\n", 'done "opened"\n'])
    assert result.status == "done" and len(planner.calls) == 2
    assert "No visible screen change" not in planner.calls[1]["messages"][1].content


def test_ws_background_table_change_before_ack_verifies_done(monkeypatch):
    """End-to-end WebSocket flow: unchanged pixels + post-action ax.elements
    arriving before the ack let step_done verify instead of refusing done."""
    from test_elements import RESULT, payload

    as_brain_host(monkeypatch, "macos")
    monkeypatch.setenv("OPENROUTER_API_KEY", "test-key")
    calls, seen = [], []

    class Planner(FakeProvider):
        async def stream(self, *a, **kw):
            calls.append(len(calls) + 1)
            for line in ("click 10 10", 'done "clicked"'):
                yield line + "\n"

    class RecordingDecider(FakeDecider):
        async def decide(self, questions, *, text="", images=(), state=None):
            seen.append(([q.name for q in questions], text))
            return await super().decide(questions, text=text, images=images, state=state)

    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: Planner())
    monkeypatch.setattr(
        "freefall.server.session.get_decider",
        lambda *_: RecordingDecider({"step_done": 0.95, "risk": 0, "needs_replan": 0.05}),
    )

    async def go():
        async with client("background", platform="macos", target_app="FixtureApp") as (ws, s):
            s.cfg.provider = "openrouter:test/planner"
            s.cfg.app_response_timeout_s = 0.2
            s.cfg.early_done_threshold = None
            await frame(ws, 18, 1.0, "white", captured=0.9)
            await send(ws, "ax.elements", **payload(RESULT, table="t1", seq=18))
            await asyncio.sleep(0.05)
            await send(ws, "input.text.append", text="show the search results")
            c = (await until(ws, "computer.commands"))["cmds"][0]
            assert c["line"] == "click 10 10"
            await frame(ws, 19, 2.0, "white", captured=1.6)
            await send(ws, "ax.elements", **payload(dict(RESULT, value="3 results"), table="t2", seq=19))
            await asyncio.sleep(0.05)
            assert s.ring.newest().seq == 19 and not s.ring.newest().changed
            await send(ws, "computer.command.results", results=[dict(cmd_id=c["cmd_id"], at=1.5, ok=True)])
            done = (await until(ws, "computer.commands"))["cmds"][0]
            assert done["line"] == 'done "clicked"'
            await send(ws, "computer.command.results", results=[dict(cmd_id=done["cmd_id"], at=2.5, ok=True)])
            return await until(ws, "task.updated", state="done")

    ev = asyncio.run(go())
    assert ev["state"] == "done" and len(calls) == 1
    assert any(qs == ["step_done"] and "3 results" in text for qs, text in seen)
