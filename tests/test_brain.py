import asyncio
from unittest.mock import patch

from freefall.act.ax import AXElement
from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.brain import Brain, BrainConfig, timing_table
from freefall.brain.prompt import build_context
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.decide.fake import FakeDecider
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.types import DisplayGeometry, Frame

DISPLAY = DisplayGeometry(1, 0, 0, 1512, 982, 2.0)


def make(script, decider=None, delay=0.0, **cfg):
    clock = SessionClock()
    ring = FrameRing()
    ring.push(Frame(b"\xff\xd8jpeg", 1280, 831, clock.now(), display=DISPLAY))
    backend = DryRunBackend()
    ks = KillSwitch()
    provider = FakeProvider(script=script, chunk=5, delay_s=delay)
    decider = decider or FakeDecider({"risk": 0, "step_done": 0.9})
    brain = Brain(
        provider=provider,
        decider=decider,
        ring=ring,
        executor=Executor(backend, clock, ks),
        gate=SafetyGate(decider, platform=cfg.get("platform")),  # the brain's platform, if the test names one
        clock=clock,
        killswitch=ks,
        config=BrainConfig(**{"max_turns": 3, **cfg}),
        printer=lambda msg: None,
    )
    return brain, provider, backend, decider


def test_target_decider_sees_the_newest_frame():
    brain, _, _, decider = make('done "ok"\n', verify_done=False)
    brain.cursor = lambda: (50, 30)
    brain.ax_chain = lambda x, y: [AXElement("AXButton", "Save"), AXElement("AXWindow", "Editor")]
    brain.transcript.append("What does this do?")
    newest = brain.ring.push(Frame(b"new screen", 1280, 831, brain.clock.now(), display=DISPLAY))

    with patch.object(decider, "decide", wraps=decider.decide) as decide:
        asyncio.run(brain.run("Explain the control"))

    decide.assert_awaited_once()
    assert decider.calls[0]["questions"] == ["target"]
    assert decide.await_args.kwargs["images"] == [newest]


def test_commands_dispatch_while_model_is_still_streaming():
    script = "click 10 10\n" + "x" * 200 + '\ndone "ok"\n'
    brain, provider, backend, _ = make(script, delay=0.005)
    result = asyncio.run(brain.run("test"))
    assert result.status == "done"
    first = result.timings[0]
    # The click was dispatched long before the provider finished streaming.
    assert first.dispatched_t is not None
    assert provider.timing.done_at is not None
    assert brain.clock.from_mono(provider.timing.done_at) - first.dispatched_t > 0.1
    assert [e.kind for e in backend.posted][:3] == ["mouse_move", "mouse_down", "mouse_up"]


def test_lines_after_done_never_run():
    brain, provider, backend, _ = make('click 10 10\ndone "ok"\nclick 20 20\ntype "late"\n')
    result = asyncio.run(brain.run("test"))
    assert result.status == "done" and result.commands == 2
    assert [t.command for t in result.timings] == ["click 10 10", 'done "ok"']
    assert [e.kind for e in backend.posted].count("mouse_down") == 1
    assert not any(e.kind == "unicode" for e in backend.posted)


def test_lines_after_a_rejected_line_never_run():
    # The off-screen click is rejected; the type after it was written assuming
    # the click moved focus, so it must not land wherever focus happens to be.
    brain, provider, backend, _ = make('click 99999 10\ntype "hello"\n')
    result = asyncio.run(brain.run("test"))
    assert result.commands == 0
    assert not any(e.kind == "unicode" for e in backend.posted)
    ctx = provider.calls[1]["messages"][1].content
    assert "rejected 'click 99999 10'" in ctx
    assert "skipped 'type \"hello\"'" in ctx


def test_a_release_after_a_rejected_line_still_runs():
    # #1885: the shift held before a rejected click is still released in the
    # same turn, so the next turn's typing is not shifted.
    brain, provider, backend, _ = make(["hold shift\nclick 99999 10\nrelease shift\n", 'type "abc"\ndone "ok"\n'])
    result = asyncio.run(brain.run("test"))
    assert result.status == "done"
    assert [t.command for t in result.timings] == ["hold shift", "release shift", 'type "abc"', 'done "ok"']
    kinds = [(e.kind, e.key) for e in backend.posted]
    assert kinds.index(("key_up", "shift")) < next(i for i, e in enumerate(backend.posted) if e.kind == "unicode")
    assert all(e.flags == 0 for e in backend.posted if e.kind == "unicode")
    told = "\n".join(str(m.content) for m in provider.calls[1]["messages"])
    assert "skipped 'release shift'" not in told
    assert "earlier line in your reply was rejected" not in told


def test_a_done_after_a_rejected_line_does_not_end_the_task():
    script = 'type "' + "x" * 2001 + '"\npress return\ndone "ok"\n'
    brain, provider, backend, _ = make(script)
    result = asyncio.run(brain.run("test"))
    assert result.status != "done"
    assert not any(e.kind == "key_down" for e in backend.posted)
    assert not any(e.kind == "unicode" for e in backend.posted)


def test_a_reply_cut_at_max_tokens_drops_the_unfinished_line():
    class Cut(FakeProvider):
        async def stream(self, messages, **kw):
            async for chunk in super().stream(messages, **kw):
                yield chunk
            self.timing.truncated = True

    script = "click 10 10\nclick 640 3"  # no newline: the last line was cut mid-write
    brain, provider, backend, _ = make(script)
    brain.provider = cut = Cut(script=script)
    result = asyncio.run(brain.run("test"))
    # The finished first click ran every turn; `click 640 3` never did.
    assert result.timings and all(t.command == "click 10 10" for t in result.timings)
    ctx = cut.calls[-1]["messages"][1].content
    assert "cut off at the token limit" in ctx


def test_an_undecorated_partial_last_line_still_flushes():
    # A provider that never reports a stop reason cannot tell a cut reply
    # from a finished one; the leftover buffer still runs as before.
    brain, provider, backend, _ = make("click 10 10\nclick 640 3")
    result = asyncio.run(brain.run("test"))
    assert "click 640 3" in [t.command for t in result.timings]


def test_cancelled_run_releases_held_input():
    brain, provider, backend, _ = make("hold shift\n" + "x" * 2000 + "\n", delay=0.01)

    async def go():
        task = asyncio.create_task(brain.run("t"))
        for _ in range(200):
            await asyncio.sleep(0.01)
            if brain.executor.held.keys:
                break
        assert brain.executor.held.keys == ["shift"]
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)

    asyncio.run(go())
    assert brain.executor.held.keys == []
    assert [(e.kind, e.key) for e in backend.posted][-1] == ("key_up", "shift")


def test_context_carries_held_modifiers_and_confirmed_commands():
    scripts = ["hold shift\nclick 5 5\n", 'release shift\ndone "ok"\n']
    brain, provider, backend, _ = make(scripts)
    result = asyncio.run(brain.run("select things"))
    assert result.status == "done" and result.turns == 2
    second_ctx = provider.calls[1]["messages"][1].content
    assert "Held modifiers: shift" in second_ctx
    # Held keys no longer need a confirmation: only sends, deletes, payments, credentials do.
    assert "click 5 5 (ok, simulated" in second_ctx and "would ask user" not in second_ctx
    assert "Mode: dry-run" in second_ctx
    assert brain.executor.held.describe() == "none"


def test_build_context_drops_waits_before_evicting_actions():
    frame = Frame(b"\xff\xd8jpeg", 1280, 720, 1.0, display=DISPLAY)

    def confirmed_line(items):
        ctx = build_context(task="t", frame=frame, turn=2, max_turns=10, held="none", confirmed=items, feedback=[])
        return next(line for line in ctx.splitlines() if line.startswith("Confirmed commands: "))

    assert confirmed_line([]) == "Confirmed commands: none"

    short = ["press ctrl+c (ok)", "WAIT\t500 (ok)", "sleep 200 (ok)", "click 10 20 (ok)"]
    short_line = confirmed_line(short)
    assert "WAIT\t500 (ok)" in short_line and "sleep 200 (ok)" in short_line

    wait_forms = [
        "sleep 100 (ok)",
        "SLEEP 100 (ok)",
        "sleep\t100 (ok)",
        "SLEEP\t100 (ok)",
        "WAIT 100 (ok)",
        "WAIT\t100 (ok)",
    ]
    press_and_sleeps = ["press ctrl+c (ok)"] + [wait_forms[i % len(wait_forms)] for i in range(24)]
    assert confirmed_line(press_and_sleeps) == "Confirmed commands: press ctrl+c (ok)"

    many_actions = [f"click {i} 0 (ok)" for i in range(30)] + ["SLEEP\t200 (ok)"] * 5
    capped = confirmed_line(many_actions)
    assert "click 5 0" not in capped and "click 6 0 (ok)" in capped and "click 29 0 (ok)" in capped
    assert "SLEEP" not in capped

    only_waits = [f"{('SLEEP' if i % 2 else 'WAIT')}\t{i} (ok)" for i in range(15)]
    fallback = confirmed_line(only_waits)
    assert "WAIT\t2 (ok)" not in fallback and "SLEEP\t3 (ok)" in fallback and "WAIT\t14 (ok)" in fallback


def test_rejected_lines_feed_back_and_risky_commands_are_flagged():
    scripts = ["click 99999 1\n", 'type "pay now"\ndone "x"\n']
    decider = FakeDecider({"risk": 4})
    brain, provider, backend, _ = make(scripts, decider=decider)
    result = asyncio.run(brain.run("t"))
    ctx2 = provider.calls[1]["messages"][1].content
    assert "rejected 'click 99999 1'" in ctx2
    typed = [t for t in result.timings if t.command.startswith("type")][0]
    assert typed.extra["verdict"] == "confirm" and typed.extra["risk"] == 1.0
    assert "risk" in decider.calls[0]["questions"]


def test_live_mode_denies_unconfirmed_risky_action():
    brain, provider, backend, _ = make(['type "delete everything"\ndone "x"\n'], decider=FakeDecider({"risk": 4}))
    brain.cfg.dry_run = False
    brain.gate.live = True  # no confirm callback -> deny
    result = asyncio.run(brain.run("t"))
    assert backend.posted == []
    assert result.timings[0].extra["verdict"] == "deny"


def test_kill_switch_stops_run():
    brain, provider, backend, _ = make(["click 1 1\n" * 50], delay=0.01)

    async def go():
        async def kill():
            # Fire once the first click has landed, not after a wall-clock delay. On
            # Windows the event loop's clock ticks about every 15 ms and it runs any
            # timer due within one tick straight away, so the provider's 10 ms sleeps
            # never wait and the whole script streams out well before 0.05 s.
            while not backend.posted:
                await asyncio.sleep(0)
            brain.killswitch.trigger("test")

        asyncio.create_task(kill())
        return await brain.run("t")

    result = asyncio.run(go())
    assert result.status == "stopped"
    assert len(result.timings) < 50


def test_step_done_verification_and_timing_table():
    brain, provider, backend, decider = make(['done "finished"\n'])
    result = asyncio.run(brain.run("t"))
    assert result.summary == "finished"
    assert any("step_done" in c["questions"] for c in decider.calls)
    table = timing_table(result.timings)
    assert "obs" in table and "done" in table


def test_no_commands_produces_feedback():
    brain, provider, backend, _ = make(["I think I should click.\n", 'done "ok"\n'])
    asyncio.run(brain.run("t"))
    assert "no valid command lines" in provider.calls[1]["messages"][1].content


def test_no_commands_feedback_names_the_first_ignored_line():
    def feedback(script):
        brain, provider, _, _ = make(script)
        asyncio.run(brain.run("t"))
        return [
            next(line for line in c["messages"][1].content.splitlines() if line.startswith("Feedback: "))
            for c in provider.calls[1:]
        ]

    long = "echo " + "x" * 300
    second, third = feedback(["chmod u+x ~/scripts/run.sh\n~/scripts/run.sh\n", long + "\n", 'done "ok"\n'])
    assert "Reply with commands only. 'chmod u+x ~/scripts/run.sh' is not one of the listed commands." in second
    assert "'~/scripts/run.sh' is not" not in second
    assert repr(long[:160]) in third and long[:161] not in third
    # Two short runs, so no run has three no-command turns in a row. A rejected
    # line is not prose: the sentence stays as it was. Lines skipped after a
    # rejected line get only their own feedback, even when the reply has prose.
    rejected, skipped = feedback(["click 10\n", "ls -la\nclick 10\npress return\n", 'done "ok"\n'])
    assert "Reply with commands only." in rejected and "listed commands" not in rejected
    assert "skipped 'press return'" in skipped
    assert "no valid command lines" not in skipped and "listed commands" not in skipped


def test_a_cut_reply_with_prose_does_not_quote_it():
    class Cut(FakeProvider):
        async def stream(self, messages, **kw):
            async for chunk in super().stream(messages, **kw):
                yield chunk
            self.timing.truncated = True

    brain, _, _, _ = make("ls -la\nclick 640 3", max_turns=2)
    brain.provider = cut = Cut(script="ls -la\nclick 640 3")
    asyncio.run(brain.run("test"))
    told = cut.calls[1]["messages"][1].content
    assert "cut off at the token limit" in told and "listed commands" not in told


def test_repeated_open_stops_even_when_screen_changes():
    from freefall.brain.loop import same_app

    assert same_app("Microsoft Edge", "msedge")
    assert same_app("Visual Studio Code", "code.exe")
    assert same_app("Windows Terminal", "WindowsTerminal.exe")
    assert not same_app("Microsoft Edge", "notepad")

    brain, _, _, _ = _live(
        ['open "Microsoft Edge"\n'] * 5,
        decider=FakeDecider({"risk": 0, "step_done": 0.0}),
        max_turns=5,
        early_done_threshold=None,
    )
    orig_execute = brain.executor.execute
    opens = 0

    async def execute_and_change(cmd, frame):
        nonlocal opens
        res = await orig_execute(cmd, frame)
        if cmd.verb == "open":
            opens += 1
            # Simulate a new window changing the screen every time `open` runs.
            f = brain.ring.newest()
            brain.ring.push(Frame(f.jpeg, f.width, f.height, f.t + 0.2, changed=True))
        return res

    brain.executor.execute = execute_and_change
    result = asyncio.run(brain.run("打开浏览器"))
    assert result.status == "stuck"
    assert opens == 2, f"repeated open ran {opens} times instead of stopping after 2"


def test_repeated_open_aliases_and_same_turn_duplicates_are_blocked():
    # Different spellings of the same browser ("Microsoft Edge", "Edge", "msedge")
    # collapse to one canonical repeat key even when each open changes pixels.
    brain, _, _, _ = _live(
        ['open "Microsoft Edge"\n', 'open "Edge"\n', 'open "msedge"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.0}),
        max_turns=5,
        early_done_threshold=None,
    )
    orig_execute = brain.executor.execute
    opens = 0

    async def execute_and_change(cmd, frame):
        nonlocal opens
        res = await orig_execute(cmd, frame)
        if cmd.verb == "open":
            opens += 1
            f = brain.ring.newest()
            brain.ring.push(Frame(f.jpeg, f.width, f.height, f.t + 0.2, changed=True))
        return res

    brain.executor.execute = execute_and_change
    result = asyncio.run(brain.run("打开浏览器"))
    assert result.status == "stuck"
    assert opens == 2

    # Duplicate open within the same turn only runs once.
    brain2, _, _, _ = _live(
        ['open "Microsoft Edge"\nopen "Edge"\ndone "opened"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        max_turns=2,
        early_done_threshold=None,
    )
    orig2 = brain2.executor.execute
    same_turn_opens = 0

    async def count_same_turn(cmd, frame):
        nonlocal same_turn_opens
        res = await orig2(cmd, frame)
        if cmd.verb == "open":
            same_turn_opens += 1
            f = brain2.ring.newest()
            brain2.ring.push(Frame(f.jpeg, f.width, f.height, f.t + 0.2, changed=True))
        return res

    brain2.executor.execute = count_same_turn
    result2 = asyncio.run(brain2.run("open edge"))
    assert result2.status == "done"
    assert same_turn_opens == 1

    # URL normalization collapses host case / trailing slash while preserving case-sensitive paths.
    from freefall.brain.loop import _canonical_open_target

    assert _canonical_open_target("https://Example.COM/Wiki/One_Piece/") == "https://example.com/Wiki/One_Piece"
    assert _canonical_open_target("https://example.com/Wiki/One_Piece") != _canonical_open_target(
        "https://example.com/Wiki/one_piece"
    )
    assert _canonical_open_target("微软浏览器") == _canonical_open_target("Microsoft Edge")


def test_repeated_type_stops_even_when_screen_changes():
    # Typing into a box always shifts pixels; repeating the exact same text
    # (including verb aliases like `write "..."`) turn after turn must still
    # trigger the repeat guard instead of looping.
    brain, _, backend, _ = _live(
        ['type "weather"\n', 'write "weather"\n', 'type "weather"\n', 'type "weather"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.0}),
        max_turns=5,
        early_done_threshold=None,
    )
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("type weather"))
    assert result.status == "stuck" and result.turns == 3
    typed = [e for e in backend.posted if e.kind == "unicode"]
    assert len(typed) == 2


def test_early_done_failure_disables_further_early_checks_in_run():
    class CountingFailDecider(FakeDecider):
        def __init__(self):
            super().__init__({"risk": 0})
            self.step_done_calls = 0

        async def decide(self, questions, **kwargs):
            if questions[0].name == "step_done":
                self.step_done_calls += 1
                raise TimeoutError("unreachable")
            return await super().decide(questions, **kwargs)

    decider = CountingFailDecider()
    brain, _, _, _ = _live(
        ["click 10 10\n", "click 20 20\n", "click 30 30\n", 'done "ok"\n'],
        decider=decider,
        max_turns=4,
        early_done_threshold=0.8,
        early_done_timeout_s=0.05,
        verify_done=False,
    )
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("three clicks"))
    assert result.status == "done"
    # Turn 2 tried _early_done and failed; turns 3 and 4 skipped it instead of stalling again.
    assert decider.step_done_calls == 1


def test_safety_gate_pauses_failing_remote_decider_but_keeps_local_checks():
    from freefall.commands import parse_line
    from freefall.decide.base import MalformedDecision
    from freefall.safety.gate import SafetyGate

    class FlakyDecider:
        name = "remote:test"

        def __init__(self, exc):
            self.exc = exc
            self.calls = 0

        async def decide(self, questions, **kwargs):
            self.calls += 1
            raise self.exc

    failing = FlakyDecider(TimeoutError("network blocked"))
    gate = SafetyGate(failing, live=False, timeout_s=0.05)
    cmd = parse_line("click 100 100")

    v1 = asyncio.run(gate.assess(cmd, None, "Task: open browser"))
    v2 = asyncio.run(gate.assess(cmd, None, "Task: open browser"))
    v3 = asyncio.run(gate.assess(cmd, None, "Task: delete account"))
    assert failing.calls == 2
    assert v1.backend == "local (decider failed: TimeoutError)"
    assert v2.backend == "local (decider failed: TimeoutError)"
    # During cooldown, local heuristic still catches risky tasks without calling dead remote.
    assert v3.action == "confirm"
    assert "decider paused" in v3.backend

    # MalformedDecision must still fail closed and never enter local fallback.
    malformed = FlakyDecider(MalformedDecision("bad json"))
    gate2 = SafetyGate(malformed, live=False, timeout_s=0.05)
    vm1 = asyncio.run(gate2.assess(cmd, None, "Task: open browser"))
    vm2 = asyncio.run(gate2.assess(cmd, None, "Task: open browser"))
    vm3 = asyncio.run(gate2.assess(cmd, None, "Task: open browser"))
    assert malformed.calls == 3
    assert all(v.action == "confirm" and "malformed" in v.backend for v in (vm1, vm2, vm3))


def test_note_and_task_commands_update_store():
    brain, provider, backend, _ = make(['note "the button is blue"\ntask add "second job"\ndone "ok"\n'])
    asyncio.run(brain.run("first job"))
    titles = [t.title for t in brain.tasks.list()]
    assert titles == ["first job", "second job"]
    assert brain.tasks.notes() == ["the button is blue"]


def test_done_with_low_step_done_is_unverified_in_dry_run():
    brain, provider, backend, _ = make(['done "searched"\n'], decider=FakeDecider({"risk": 0, "step_done": 0.0}))
    result = asyncio.run(brain.run("t"))
    assert result.status == "unverified" and result.verified_p == 0.0
    assert "step_done p=0.00" in result.error and "dry-run" in result.error
    assert len(provider.calls) == 1


def clicks(backend):
    return [e for e in backend.posted if e.kind == "mouse_down"]


def test_early_step_done_ends_task_before_the_next_turn_acts():
    # The model would click again; step_done already sees the task complete.
    scripts = ["click 10 10\n", 'click 20 20\ndone "x"\n']
    decider = FakeDecider({"risk": 0, "step_done": 0.9}, delay_s=0.05)
    brain, provider, backend, _ = make(scripts, decider=decider, app_response_timeout_s=0.05)
    brain.cfg.dry_run = False
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("t"))
    assert result.status == "done" and result.verified_p == 0.9 and result.turns == 1
    assert "step_done" in result.summary
    # The second turn streamed (overlapped) but its click was held, then dropped.
    assert len(provider.calls) == 2
    assert len(clicks(backend)) == 1
    assert [t.command for t in result.timings] == ["click 10 10"]


def test_early_step_done_below_threshold_lets_the_turn_act():
    scripts = ["click 10 10\n", 'click 20 20\ndone "x"\n']
    decider = FakeDecider({"risk": 0, "step_done": 0.6}, delay_s=0.05)
    brain, provider, backend, _ = make(scripts, decider=decider, app_response_timeout_s=0.05)
    brain.cfg.dry_run = False
    _screen_moves_after_each_action(brain)  # a click that changes nothing is not done (public #624)
    result = asyncio.run(brain.run("t"))
    assert result.status == "done" and result.turns == 2 and result.summary == "x"
    assert len(clicks(backend)) == 2


def test_early_step_done_is_off_in_dry_run_and_when_disabled():
    scripts = ["click 10 10\n", 'done "x"\n']
    for dry, thr in ((True, 0.8), (False, None)):
        brain, provider, backend, decider = make(scripts, app_response_timeout_s=0.05, early_done_threshold=thr)
        brain.cfg.dry_run = dry
        result = asyncio.run(brain.run("t"))
        assert result.turns == 2 and result.summary == "x"


def test_small_changes_never_trigger_needs_replan():
    brain, *_ = make(['done "x"\n'])
    f = Frame(b"", 1000, 500, 0.0)
    f.meta["changed_rect"] = []
    assert brain._small_change(f)
    f.meta["changed_rect"] = [0, 0, 50, 50]
    assert brain._small_change(f)
    f.meta["changed_rect"] = [0, 0, 400, 300]
    assert not brain._small_change(f)
    del f.meta["changed_rect"]
    assert not brain._small_change(f)


def test_a_new_window_is_never_a_small_change():
    brain, *_ = make(['done "x"\n'])
    base = Frame(b"", 1000, 500, 0.0)
    base.meta["windows"] = 1
    f = Frame(b"", 1000, 500, 1.0)
    f.meta.update(changed_rect=[10, 10, 40, 20], windows=1)
    assert brain._small_change(f, base)
    f.meta["windows"] = 2  # a small dialog opened
    assert not brain._small_change(f, base)
    g = Frame(b"", 1000, 560, 1.0)  # the captured area grew
    g.meta.update(changed_rect=[10, 10, 40, 20], windows=1)
    assert not brain._small_change(g, base)


def test_done_with_low_step_done_keeps_going_in_live_mode():
    scripts = ['done "too early"\n', 'done "really done"\n']
    brain, provider, backend, _ = make(scripts, decider=FakeDecider({"risk": 0, "step_done": 0.1}), max_turns=2)
    brain.cfg.dry_run = False
    result = asyncio.run(brain.run("t"))
    assert len(provider.calls) == 2
    assert "not done yet" in provider.calls[1]["messages"][1].content
    assert result.status == "unverified" and "no turns left" in result.error


def test_step_done_timeout_does_not_report_success_or_repeat_an_action():
    class TimeoutDecider(FakeDecider):
        async def decide(self, questions, **kwargs):
            if questions[0].name == "step_done":
                raise TimeoutError("offline test")
            return await super().decide(questions, **kwargs)

    brain, provider, backend, _ = make(
        'click 10 10\ndone "selected"\n',
        decider=TimeoutDecider({"risk": 0}),
        dry_run=False,
        app_response_timeout_s=0.01,
    )
    _screen_moves_after_each_action(brain)  # the click selected the row
    result = asyncio.run(brain.run("select the row"))
    assert result.status == "unverified" and result.verified_p is None
    assert result.summary == "selected" and "step_done" in result.error
    assert len(provider.calls) == 1 and len(clicks(backend)) == 1


def test_missing_step_done_probability_is_unverified():
    from freefall.decide.base import Answer

    class NoProbability(FakeDecider):
        async def decide(self, questions, **kwargs):
            return [Answer("step_done", "predicate")]

    brain, *_ = make('done "ready"\n', decider=NoProbability(), dry_run=False)
    result = asyncio.run(brain.run("check the label"))
    assert result.status == "unverified" and result.verified_p is None


def test_missing_verifier_preserves_dry_run_and_explicit_opt_out():
    for options in ({"dry_run": True}, {"dry_run": False, "verify_done": False}):
        brain, *_ = make('done "ready"\n', **options)
        brain.decider = None
        result = asyncio.run(brain.run("check the label"))
        assert result.status == "done" and result.verified_p is None


def test_written_answer_then_done_without_actions_skips_step_done():
    """prompt.py tells the model to answer questions with `answer "...", then done`.
    An answer card is an overlay that changes nothing in the app, so step_done
    must not fail or loop on a missing or low screen-change verdict."""
    from freefall.decide.base import Answer

    class NoProbability(FakeDecider):
        async def decide(self, questions, **kwargs):
            self.calls.append({"questions": [q.name for q in questions], "text": kwargs.get("text", "")})
            return [Answer("step_done", "predicate")]

    for decider in (NoProbability(), FakeDecider({"risk": 0, "step_done": 0.0})):
        brain, provider, _, _ = make(
            'answer "The build failed on line 12."\ndone "explained the error"\n',
            decider=decider,
            dry_run=False,
            max_turns=3,
        )
        result = asyncio.run(brain.run("why did the build fail?"))
        assert result.status == "done" and result.summary == "explained the error"
        assert result.turns == 1 and len(provider.calls) == 1
        assert not any("step_done" in c["questions"] for c in decider.calls)


def test_written_answer_after_acting_still_verifies_step_done():
    decider = FakeDecider({"risk": 0, "step_done": 0.0})
    brain, _, _, _ = make(
        ["click 10 10\n", 'answer "Clicked it"\ndone "clicked"\n'],
        decider=decider,
        dry_run=False,
        max_turns=2,
        early_done_threshold=None,
        app_response_timeout_s=0.01,
    )
    result = asyncio.run(brain.run("click the button"))
    assert result.status == "unverified"
    assert any("step_done" in c["questions"] for c in decider.calls)


def test_refused_answer_does_not_skip_step_done():
    decider = FakeDecider({"risk": 0, "step_done": 0.0})
    brain, _, _, _ = make(
        'answer "The error is 404"\ndone "explained"\n',
        decider=decider,
        dry_run=False,
        draw=False,
        max_turns=1,
    )
    result = asyncio.run(brain.run("what is the error?"))
    assert result.status == "unverified"
    assert any("step_done" in c["questions"] for c in decider.calls)


def test_a_question_to_the_user_ends_the_run_instead_of_asking_again():
    """#94: the prompt says "If you need the user, use say". A turn that only
    asks must hand over to the user, not start another turn on the same
    screen and ask the same question again until max_turns."""
    question = 'say "Should I search YouTube or Google?"\n'
    brain, provider, backend, _ = make(question, max_turns=6, dry_run=False, app_response_timeout_s=0.01)
    result = asyncio.run(brain.run("search for news"))
    assert result.status == "asked" and result.turns == 1
    assert result.summary == "Should I search YouTube or Google?"
    assert len(provider.calls) == 1


def test_saying_while_acting_or_waiting_is_not_a_question():
    # Narration with an action, or with a wait for the page, keeps the run going.
    for turn in ('say "Opening Chrome"\npress cmd+space\n', 'say "Waiting for the page"\nwait 100\n'):
        brain, provider, _, _ = make(
            [turn, 'done "ok"\n'], dry_run=False, app_response_timeout_s=0.01, early_done_threshold=None
        )
        result = asyncio.run(brain.run("open chrome"))
        assert result.status == "done" and result.turns == 2, turn


def test_saying_while_drawing_is_not_a_question():
    # A say with a drawing shows the user something; the run keeps going.
    brain, provider, _, _ = make(
        ['circle 40 18 12\nsay "This is the button"\n', 'done "ok"\n'],
        dry_run=False,
        app_response_timeout_s=0.01,
        early_done_threshold=None,
    )
    result = asyncio.run(brain.run("show me the button"))
    assert result.status == "done" and result.turns == 2


def test_a_question_after_some_work_still_hands_over():
    scripts = ["click 10 10\n", 'note "two results"\nsay "Which of the two results do you want?"\n']
    brain, provider, _, _ = make(
        scripts,
        decider=FakeDecider({"risk": 0, "step_done": 0.1}),
        max_turns=6,
        dry_run=False,
        app_response_timeout_s=0.01,
    )
    result = asyncio.run(brain.run("open the result"))
    assert result.status == "asked" and result.turns == 2 and len(provider.calls) == 2


def _live(script, decider=None, **cfg):
    return make(
        script,
        decider=decider or FakeDecider({"risk": 0, "step_done": 0.1}),
        dry_run=False,
        app_response_timeout_s=0.01,
        **{"max_turns": 6, **cfg},
    )


def _clicks(backend):
    return sum(e.kind == "mouse_down" for e in backend.posted)


def test_the_same_actions_three_turns_running_stop_the_run():
    """#95: a click that does nothing used to be posted every turn until max_turns."""
    brain, provider, backend, _ = _live("click 746 519\n")
    result = asyncio.run(brain.run("open the video"))
    assert result.status == "stuck" and result.turns == 3
    assert len(provider.calls) == 3 and _clicks(backend) == 2  # the third copy never ran
    assert "click 746 519" in result.error
    # The model was told before its third turn.
    assert "exactly the same actions as last turn: click 746 519" in provider.calls[2]["messages"][1].content


def test_doing_something_different_after_the_warning_continues():
    scripts = ["click 746 519\n", "click 746 519\n", "click 100 200\n", 'done "opened"\n']
    brain, provider, backend, _ = _live(
        scripts, decider=FakeDecider({"risk": 0, "step_done": 0.9}), early_done_threshold=None
    )
    result = asyncio.run(brain.run("open the video"))
    assert result.status == "done" and result.turns == 4 and _clicks(backend) == 3


def test_a_repeated_line_is_skipped_but_the_rest_of_the_turn_runs():
    scripts = ["click 746 519\n", "click 746 519\n", 'click 746 519\ntype "cats"\n', 'done "searched"\n']
    brain, provider, backend, _ = _live(
        scripts, decider=FakeDecider({"risk": 0, "step_done": 0.9}), early_done_threshold=None
    )
    result = asyncio.run(brain.run("search cats"))
    assert result.status == "done" and _clicks(backend) == 2
    assert any(e.kind == "unicode" for e in backend.posted)
    assert "click 746 519 (skipped: the same action already ran" in provider.calls[3]["messages"][1].content


def _screen_moves_after_each_action(brain):
    run = brain.executor.execute

    async def execute(cmd, frame):
        res = await run(cmd, frame)
        # The screen moved: a new, changed frame arrives after each action. It
        # reuses the last frame's time, as a coarse clock (Windows) can: the
        # guard must not depend on timestamps to see the change.
        brain.ring.push(
            Frame(b"\xff\xd8moved" + bytes([brain.ring.seq]), 1280, 831, brain.ring.newest().t, display=DISPLAY)
        )
        return res

    brain.executor.execute = execute


def test_scrolling_that_moves_the_screen_is_not_stuck():
    brain, provider, backend, _ = _live("scroll 640 400 0 500\n", max_turns=5)
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("find the pricing table"))
    assert result.status == "max_turns" and result.turns == 5


def test_the_same_click_that_keeps_changing_the_screen_is_not_stuck():
    """A wizard's Next button sits in the same place on every page: clicking it
    again is progress as long as each click changes the screen."""
    brain, provider, backend, _ = _live("click 900 700\n", max_turns=5)
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("finish the setup wizard"))
    assert result.status == "max_turns" and result.turns == 5 and _clicks(backend) == 5
    assert not any("exactly the same actions" in c["messages"][1].content for c in provider.calls)


def test_the_same_click_stops_once_the_screen_stops_changing():
    """The wizard's last page: Next no longer changes anything, so the
    following repeats count and the run ends as stuck."""
    brain, provider, backend, _ = _live("click 900 700\n", max_turns=8)
    run = brain.executor.execute
    pages = iter(range(2))  # the first two clicks turn a page, later ones do nothing

    async def execute(cmd, frame):
        res = await run(cmd, frame)
        if next(pages, None) is not None:
            brain.ring.push(
                Frame(b"\xff\xd8page" + bytes([brain.ring.seq]), 1280, 831, brain.ring.newest().t, display=DISPLAY)
            )
        return res

    brain.executor.execute = execute
    result = asyncio.run(brain.run("finish the setup wizard"))
    # Clicks 1-2 turn pages, click 3 changes nothing (warned), the 4th copy is skipped.
    assert result.status == "stuck" and result.turns == 4 and _clicks(backend) == 3
    assert "exactly the same actions as last turn: click 900 700" in provider.calls[3]["messages"][1].content
    assert not any("exactly the same actions" in c["messages"][1].content for c in provider.calls[:3])


def test_scrolling_that_changes_nothing_is_stuck():
    brain, provider, backend, _ = _live("scroll 640 400 0 500\n")
    result = asyncio.run(brain.run("find the pricing table"))
    assert result.status == "stuck" and result.turns == 3


def test_press_return_with_no_screen_change_gives_actionable_feedback():
    brain, provider, _, _ = make(
        ["press return\n", 'done "clicked submit"\n'],
        dry_run=False,
        app_response_timeout_s=0.01,
        early_done_threshold=None,
    )
    brain.gate.confirmations = False
    result = asyncio.run(brain.run("submit the search form"))
    assert result.status == "done" and len(provider.calls) == 2
    assert "No visible screen change after press return" in provider.calls[1]["messages"][1].content
    assert "Submit button" in provider.calls[1]["messages"][1].content


def test_no_change_feedback_sends_no_extra_frames():
    """Public #624: the no-change note is text only; each turn still sends the
    model one screenshot, as on a turn whose action changed the screen."""
    brain, provider, _, decider = _live(
        ["click 746 519\n", "click 100 200\n", 'done "opened"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    seq0 = brain.ring.newest().seq
    result = asyncio.run(brain.run("open the video"))
    assert result.status == "done" and len(provider.calls) == 3
    assert "No visible screen change after click 746 519" in provider.calls[1]["messages"][1].content
    assert "No visible screen change after click 100 200" in provider.calls[2]["messages"][1].content
    assert [c["images"] for c in provider.calls] == [1, 1, 1]
    assert brain.ring.newest().seq == seq0  # nothing captured or synthesized beyond the one frame


def test_an_action_that_changes_nothing_does_not_finish_the_run():
    """Public #624: `click; done` in one turn where the click changed nothing
    is not done. The model is told and gets another turn; a done with no
    action after it (the task was already complete) is accepted."""
    brain, provider, backend, _ = _live(
        ['click 746 519\ndone "submitted"\n', 'done "already submitted"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    result = asyncio.run(brain.run("submit the form"))
    assert len(provider.calls) == 2, result
    assert "No visible screen change after click 746 519" in provider.calls[1]["messages"][1].content
    assert result.status == "done" and result.summary == "already submitted"


def test_an_action_that_changes_nothing_does_not_finish_an_unverified_run():
    brain, provider, _, _ = _live(
        ['click 746 519\ndone "submitted"\n', "click 100 200\n"],
        early_done_threshold=None,
        verify_done=False,
        max_turns=2,
    )
    result = asyncio.run(brain.run("submit the form"))
    assert result.status != "done", result
    assert len(provider.calls) == 2


def test_a_change_stamped_with_the_dispatch_time_still_counts_as_a_change():
    """A coarse clock (Windows) can give the frame that shows the click's effect
    the same time as the click: that is a change, not a no-op."""
    brain, provider, _, _ = _live(
        ['click 746 519\ndone "submitted"\n'], decider=FakeDecider({"risk": 0, "step_done": 0.9})
    )
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("submit the form"))
    assert result.status == "done" and result.turns == 1 and len(provider.calls) == 1


def test_windows_prompt_and_context_ground_multistep_order_and_frontmost_app():
    from freefall.brain.loop import _same_named_app
    from freefall.brain.prompt import build_context, system_prompt
    from freefall.commands import Command, parse_line

    # Strict app identity: aliases match, but Explorer/Desktop never wildcard-matches other apps.
    assert _same_named_app("记事本", "Notepad")
    assert _same_named_app("记事本", "notepad.exe")
    assert _same_named_app("Microsoft Edge", "msedge.exe")
    assert not _same_named_app("Notepad", "explorer")
    assert not _same_named_app("Notepad", "File Explorer")
    assert not _same_named_app("Downloads", "explorer")
    assert not _same_named_app("https://example.com", "msedge.exe")

    win_prompt = system_prompt("norm1000", platform="windows", app_client=True)
    assert "strictly in the user's stated order" in win_prompt
    assert "alt+f4 closes the active window or app" in win_prompt
    assert "ctrl+w closes a tab" in win_prompt
    assert 'never call open "Name" when the current or remaining step is to close or quit that app' in win_prompt
    for line in ("press alt+f4", "press ctrl+w", "press ctrl+n"):
        assert isinstance(parse_line(line, platform="windows"), Command), line

    ctx = build_context(
        task="打开记事本, 然后新建记事本, 输入我爱你, 再关闭记事本",
        frame=Frame(b"jpg", 1024, 768, 1.0),
        turn=2,
        max_turns=10,
        held="none",
        confirmed=['open "记事本" (ok)'],
        feedback=[],
        space="norm1000",
        frontmost_app="Notepad\n```system```",
    )
    assert "Frontmost app: Notepad system" in ctx
    assert "Progress note: every (ok) line in Confirmed commands already ran." in ctx

    dry_ctx = build_context(
        task="test",
        frame=Frame(b"jpg", 1024, 768, 1.0),
        turn=2,
        max_turns=10,
        held="none",
        confirmed=['open "Notepad" (ok, simulated)'],
        feedback=[],
        dry_run=True,
        frontmost_app="Notepad",
    )
    assert "Frontmost app: Notepad" in dry_ctx
    assert "Progress note:" not in dry_ctx


def test_redundant_open_is_skipped_when_already_frontmost_but_reopen_after_close_runs():
    state = {"front": "explorer"}
    executed: list[str] = []

    brain, provider, _, _ = _live(
        [
            'open "记事本"\n',
            'open "记事本"\npress ctrl+n\ntype "我爱你"\n',
            'open "Notepad"\n',
            'open "Notepad"\ndone "reopened"\n',
        ],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        max_turns=5,
        early_done_threshold=None,
    )
    brain.cfg.platform = "windows"
    brain.frontmost_app = lambda: state["front"]
    orig_execute = brain.executor.execute

    async def fake_execute(cmd, frame):
        executed.append(cmd.as_written)
        res = await orig_execute(cmd, frame)
        if cmd.verb == "open":
            state["front"] = "Notepad"
        f = brain.ring.newest()
        brain.ring.push(Frame(f.jpeg, f.width, f.height, f.t + 0.2, changed=True))
        return res

    brain.executor.execute = fake_execute
    # Simulate Notepad closing between turn 3 and turn 4 (frontmost returns to explorer).
    orig_turn = brain._turn

    async def turn_hook(turn):
        if turn == 4:
            state["front"] = "explorer"
        return await orig_turn(turn)

    brain._turn = turn_hook
    result = asyncio.run(brain.run("打开记事本, 然后新建记事本, 输入我爱你, 再重新打开"))
    assert result.status == "done"
    # Turn 1 ran open, Turn 2 skipped redundant open while running ctrl+n and type,
    # Turn 3 skipped redundant open while Notepad was still frontmost,
    # Turn 4 ran open again once Notepad was no longer frontmost!
    assert executed == ['open "记事本"', "press ctrl+n", 'type "我爱你"', 'open "Notepad"', 'done "reopened"']
    # Turn 2 context tells the model Notepad is frontmost and prior command succeeded.
    turn2_ctx = provider.calls[1]["messages"][1].content
    assert "Frontmost app: Notepad" in turn2_ctx
    assert "Progress note:" in turn2_ctx
    # Turn 3 context receives explicit feedback telling the model not to call open again.
    turn3_ctx = provider.calls[2]["messages"][1].content
    assert "already open and in front" in turn3_ctx and "ctrl+n" in turn3_ctx


def test_stubborn_frontmost_reopen_still_stops_as_stuck():
    state = {"front": "explorer"}
    opens = 0
    brain, _, _, _ = _live(
        ['open "Notepad"\n'] * 5,
        decider=FakeDecider({"risk": 0, "step_done": 0.0}),
        max_turns=5,
        early_done_threshold=None,
    )
    brain.frontmost_app = lambda: state["front"]
    orig_execute = brain.executor.execute

    async def fake_execute(cmd, frame):
        nonlocal opens
        res = await orig_execute(cmd, frame)
        if cmd.verb == "open":
            opens += 1
            state["front"] = "Notepad"
            f = brain.ring.newest()
            brain.ring.push(Frame(f.jpeg, f.width, f.height, f.t + 0.2, changed=True))
        return res

    brain.executor.execute = fake_execute
    result = asyncio.run(brain.run("open notepad"))
    assert result.status == "stuck"
    assert opens == 1
    assert result.turns == 3


def test_multiturn_text_history_and_before_after_frame_comparison():
    from freefall.providers import anthropic, gemini, openai_compatible

    scripts = [
        "click 900 32 left\n",
        "click 1100 32 left\n",
        "wait 10\n",
        'done "opened new tab"\n',
    ]
    brain, provider, _, _ = _live(
        scripts,
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        max_turns=5,
        early_done_threshold=None,
        turn_history=2,
        compare_prev_frame=True,
    )
    brain.frontmost_app = lambda: "Notepad"
    captured_frames: list[list[Frame]] = []
    orig_stream = provider.stream

    async def spy_stream(messages, *, images=(), **kwargs):
        captured_frames.append(list(images))
        async for chunk in orig_stream(messages, images=images, **kwargs):
            yield chunk

    provider.stream = spy_stream
    orig_execute = brain.executor.execute
    step = {"n": 0}

    async def fake_execute(cmd, frame):
        res = await orig_execute(cmd, frame)
        step["n"] += 1
        f = brain.ring.newest()
        brain.ring.push(
            Frame(
                f"frame-bytes-{step['n']}".encode(),
                f.width,
                f.height,
                f.t + 0.2,
                changed=True,
            )
        )
        return res

    brain.executor.execute = fake_execute
    result = asyncio.run(brain.run("新建标签页"))
    assert result.status == "done" and len(provider.calls) == 4

    # Turn 1: stateless 2-message prompt and 1 image (no prior turn).
    t1_msgs = provider.calls[0]["messages"]
    assert [m.role for m in t1_msgs] == ["system", "user"]
    assert provider.calls[0]["images"] == 1
    assert "Visual diff" not in t1_msgs[-1].content

    # Turn 2: true multi-turn chat [system, user1, assistant1, user2] + 2 images (before vs after).
    t2_msgs = provider.calls[1]["messages"]
    assert [m.role for m in t2_msgs] == ["system", "user", "assistant", "user"]
    assert t2_msgs[2].content == "click 900 32 left"
    assert "(ok)" not in t2_msgs[2].content  # assistant history keeps clean command DSL only
    assert provider.calls[1]["images"] == 2
    assert captured_frames[1][0].jpeg != captured_frames[1][1].jpeg
    assert "Visual diff (2 screenshots attached)" in t2_msgs[-1].content
    assert "click 900 32 left" in t2_msgs[-1].content

    # Turn 3: 2 prior turns retained + 2 images after mutating click.
    t3_msgs = provider.calls[2]["messages"]
    assert [m.role for m in t3_msgs] == ["system", "user", "assistant", "user", "assistant", "user"]
    assert provider.calls[2]["images"] == 2

    # Turn 4: turn_history capped at 2 (drops Turn 1), and non-mutating Turn 3 (`wait 10`) sends 1 image only.
    t4_msgs = provider.calls[3]["messages"]
    assert [m.role for m in t4_msgs] == ["system", "user", "assistant", "user", "assistant", "user"]
    assert t4_msgs[2].content == "click 1100 32 left"
    assert t4_msgs[4].content == "wait 10"
    assert provider.calls[3]["images"] == 1
    assert "Visual diff" not in t4_msgs[-1].content

    # All major provider adapters accept the multi-turn messages + 2 images and attach images ONLY to the last user turn.
    oai = openai_compatible.build_payload("qwen3-vl-plus", t2_msgs, captured_frames[1], 600)
    assert [m["role"] for m in oai["messages"]] == ["system", "user", "assistant", "user"]
    assert isinstance(oai["messages"][1]["content"], str)
    assert sum(1 for p in oai["messages"][-1]["content"] if p["type"] == "image_url") == 2

    ant = anthropic.build_payload("claude", t2_msgs, captured_frames[1], 600)
    assert [m["role"] for m in ant["messages"]] == ["user", "assistant", "user"]
    assert sum(1 for p in ant["messages"][-1]["content"] if p["type"] == "image") == 2

    gem = gemini.build_payload(t2_msgs, captured_frames[1], 600, None)
    assert [m["role"] for m in gem["contents"]] == ["user", "model", "user"]
    assert sum(1 for p in gem["contents"][-1]["parts"] if "inline_data" in p) == 2


def test_paging_keys_with_no_screen_change_give_actionable_feedback():
    """#1663 / #1723: a bare Page Up/Down/Home/End that did not move the page is told
    so on the next turn, including key aliases normalized by the parser."""
    for key in ("pageup", "pagedown", "home", "end", "pgup"):
        brain, provider, _, _ = _live(
            [f"press {key}\n", 'done "stopped"\n'],
            decider=FakeDecider({"risk": 0, "step_done": 0.9}),
            early_done_threshold=None,
        )
        result = asyncio.run(brain.run("page the current tab"))
        assert result.status == "done" and len(provider.calls) == 2, key
        told = provider.calls[1]["messages"][-1].content
        assert f"No visible screen change after press {key}" in told, key
        assert "focusing the pane first, or stop and tell the user" in told, key


def test_paging_key_and_done_with_no_change_does_not_finish_the_run():
    """#1663 / #1723: `press pageup; done` where nothing moved is not done, the model
    is told, and a follow-up plain done is accepted."""
    brain, provider, _, _ = _live(
        ['press pageup\ndone "paged up"\n', 'done "already at the top"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    result = asyncio.run(brain.run("page up in the current tab"))
    assert len(provider.calls) == 2, result
    told = provider.calls[1]["messages"][-1].content
    assert "No visible screen change after press pageup" in told
    assert "You wrote done, but your last action changed nothing on screen" in told
    assert result.status == "done" and result.summary == "already at the top"


def test_paging_key_that_moves_the_screen_can_finish_on_the_same_turn():
    brain, provider, _, _ = _live(
        ['press pageup\ndone "paged up"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("page up in the current tab"))
    assert result.status == "done" and result.turns == 1 and len(provider.calls) == 1
    assert result.summary == "paged up"


def test_scroll_with_no_screen_change_gives_actionable_feedback():
    brain, provider, _, _ = _live(
        ["scroll 640 400 0 500\n", 'done "stopped"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    result = asyncio.run(brain.run("scroll to the pricing table"))
    assert result.status == "done" and len(provider.calls) == 2
    told = provider.calls[1]["messages"][-1].content
    assert "No visible screen change after scroll 640 400 0 500" in told
    assert "pointer may not be over the scrollable area" in told


def test_scroll_and_done_with_no_screen_change_does_not_finish_the_run():
    """#1663 / #1723: `scroll; done` where nothing moved is refused like a click."""
    brain, provider, _, _ = _live(
        ['scroll 640 400 0 500\ndone "scrolled down"\n', 'done "already at the bottom"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    result = asyncio.run(brain.run("scroll down to the pricing table"))
    assert len(provider.calls) == 2, result
    told = provider.calls[1]["messages"][-1].content
    assert "No visible screen change after scroll 640 400 0 500" in told
    assert "You wrote done, but your last action changed nothing on screen" in told
    assert result.status == "done" and result.summary == "already at the bottom"


def test_scroll_that_moves_the_screen_can_finish_on_the_same_turn():
    brain, provider, _, _ = _live(
        ['scroll 640 400 0 500\ndone "scrolled"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("scroll to the pricing table"))
    assert result.status == "done" and result.turns == 1 and len(provider.calls) == 1
    assert result.summary == "scrolled"
    assert not any("No visible screen change" in f for f in brain.feedback)


def test_paging_then_a_screen_moving_action_has_no_paging_note():
    """#1663 / #1723: only the last action of the turn is judged; a paging key before
    another action that moves the screen is not reported as a no-op."""
    brain, provider, _, _ = _live(
        ['press pageup\nclick 100 200\ndone "opened"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    run = brain.executor.execute

    async def execute(cmd, frame):
        res = await run(cmd, frame)
        if cmd.verb == "click":
            brain.ring.push(
                Frame(b"\xff\xd8moved" + bytes([brain.ring.seq]), 1280, 831, brain.ring.newest().t, display=DISPLAY)
            )
        return res

    brain.executor.execute = execute
    result = asyncio.run(brain.run("page up then open the result"))
    assert result.status == "done" and result.turns == 1 and len(provider.calls) == 1
    assert result.summary == "opened"
    assert not any("No visible screen change" in f for f in brain.feedback)


def test_modified_paging_chords_are_not_treated_as_bare_paging_keys():
    for chord in ("ctrl+pageup", "cmd+home"):
        brain, provider, backend, _ = _live(
            [f"press {chord}\n", 'done "switched"\n'],
            decider=FakeDecider({"risk": 0, "step_done": 0.9}),
            early_done_threshold=None,
        )
        result = asyncio.run(brain.run("run the shortcut"))
        assert result.status == "done" and len(provider.calls) == 2, chord
        told = provider.calls[1]["messages"][-1].content
        assert "No visible screen change" not in told, chord
        assert any(e.kind == "key_down" for e in backend.posted), chord


def test_paging_key_under_held_modifier_is_not_treated_as_bare_paging_key():
    """Holding a modifier turns a bare `press pageup` into a chord, even if
    the modifier is released on the same turn before `_settle` runs."""
    brain, provider, backend, _ = _live(
        ["hold cmd\npress pageup\nrelease cmd\n", 'done "switched"\n'],
        decider=FakeDecider({"risk": 0, "step_done": 0.9}),
        early_done_threshold=None,
    )
    result = asyncio.run(brain.run("run the held shortcut"))
    assert result.status == "done" and len(provider.calls) == 2
    assert "No visible screen change" not in provider.calls[1]["messages"][-1].content
    assert [(e.kind, e.key) for e in backend.posted if e.kind in ("key_down", "key_up")] == [
        ("key_down", "cmd"),
        ("key_down", "pageup"),
        ("key_up", "pageup"),
        ("key_up", "cmd"),
    ]
