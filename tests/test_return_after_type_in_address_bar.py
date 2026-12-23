"""Return after plain type in a verified address/search bar runs without asking (#2048)."""

import asyncio

import pytest

from test_gate_round3 import STATE, lag, run
from test_server import send

BAR = dict(role="AXTextField", title="Address and search bar")  # Chrome's omnibox
CHAT = dict(role="AXTextArea", title="Message")


def report_bar_after_every_line():
    async def on_cmd(ws, c, ran):
        await asyncio.sleep(0.05)  # after the server noted the focus move
        await send(ws, "client.state", **STATE, ax_focus=dict(BAR, after_cmd=c["cmd_id"]))

    return on_cmd


@pytest.mark.parametrize(
    "script",
    [
        ['press return\ndone "x"\n'],
        ['type "youtube.com"\n', 'press return\ndone "x"\n'],
        ['type "youtube.com"\npress return\ndone "x"\n'],
        ["press cmd+l\n", 'type "youtube.com"\npress return\ndone "x"\n'],
        ['type "hello"\ntype " world"\npress return\ndone "x"\n'],
    ],
    ids=["return-alone", "type|return", "type+return", "cmd+l|type+return", "type+type+return"],
)
def test_return_in_the_address_bar_after_type_runs(monkeypatch, script):
    lag(monkeypatch)
    ran, asked = run(
        monkeypatch,
        [],
        script,
        focus=BAR,
        on_cmd=report_bar_after_every_line(),
        step_done=0.0,
        delay_s=0.05,
    )
    assert asked == [] and "press return" in ran, (ran, asked)


def test_return_after_type_in_chat_or_unknown_field_still_asks(monkeypatch):
    lag(monkeypatch)
    ran, asked = run(monkeypatch, [], ['type "hello"\npress return\ndone "x"\n'], focus=CHAT)
    assert asked and "press return" not in ran

    ran2, asked2 = run(monkeypatch, [], ['type "hello"\npress return\ndone "x"\n'], focus=None)
    assert asked2 == ["press return (the focused element is unknown)"] and "press return" not in ran2


def test_tab_or_shortcut_or_stale_focus_before_type_still_asks(monkeypatch):
    lag(monkeypatch)
    ran, asked = run(monkeypatch, [], ['press tab\ntype "youtube.com"\npress return\ndone "x"\n'], focus=BAR)
    assert asked == ["press return (the focused element is unknown)"] and "press return" not in ran

    ran2, asked2 = run(monkeypatch, [], ['type "youtube.com\\t"\npress return\ndone "x"\n'], focus=BAR)
    assert asked2 == ["press return (the focused element is unknown)"] and "press return" not in ran2


def test_carried_address_bar_focus_never_outlives_its_turn_without_fresh_report(monkeypatch):
    lag(monkeypatch)
    # Turn 1 types without Return; Turn 2 presses Return with NO fresh client report.
    ran, asked = run(
        monkeypatch,
        [],
        ['type "youtube.com"\n', 'press return\ndone "x"\n'],
        focus=BAR,
        step_done=0.0,
    )
    assert asked == ["press return (the focused element is unknown)"] and "press return" not in ran


@pytest.mark.parametrize("first_key", ["press return", "press space"])
def test_carried_focus_never_leaks_across_turns_after_return_or_space(monkeypatch, first_key):
    lag(monkeypatch)
    # Turn 1 types and presses Return or Space; Turn 2 presses Return with NO fresh client report.
    ran, asked = run(
        monkeypatch,
        [],
        [f'type "youtube.com"\n{first_key}\n', 'press return\ndone "x"\n'],
        focus=BAR,
        step_done=0.0,
    )
    assert asked == ["press return (the focused element is unknown)"]
    assert ran.count("press return") == (1 if first_key == "press return" else 0)


def test_second_return_in_same_turn_after_address_bar_submit_asks(monkeypatch):
    lag(monkeypatch)
    ran, asked = run(
        monkeypatch,
        [],
        ['type "youtube.com"\npress return\npress return\ndone "x"\n'],
        focus=BAR,
        step_done=0.0,
    )
    assert asked == ["press return (the focused element is unknown)"]
    assert ran.count("press return") == 1


def test_wait_between_type_and_return_drops_carried_focus(monkeypatch):
    lag(monkeypatch)
    ran, asked = run(
        monkeypatch,
        [],
        ['type "youtube.com"\nwait 50\npress return\ndone "x"\n'],
        focus=BAR,
        step_done=0.0,
    )
    assert asked == ["press return (the focused element is unknown)"] and "press return" not in ran


@pytest.mark.parametrize(
    ("stolen", "expected"),
    [
        (dict(role="AXButton", title="Delete selected"), 'press return (button "Delete selected")'),
        (CHAT, None),
        (None, "press return (the focused element is unknown)"),
    ],
    ids=["delete-button", "chat-composer", "focus-cleared"],
)
def test_same_reply_focus_steal_before_return_fails_closed(monkeypatch, stolen, expected):
    lag(monkeypatch)

    async def steal_after_first_type(ws, c, ran):
        if c["line"] == 'type "you"':
            state = dict(STATE)
            if stolen is not None:
                state["ax_focus"] = dict(stolen, after_cmd=c["cmd_id"])
            await send(ws, "client.state", **state)
            await asyncio.sleep(0.05)

    ran, asked = run(
        monkeypatch,
        [],
        ['type "you"\ntype "tube.com"\npress return\ndone "x"\n'],
        focus=BAR,
        on_cmd=steal_after_first_type,
        step_done=0.0,
        delay_s=0.0,
    )
    assert "press return" not in ran
    if expected is not None:
        # Focus steal to Delete button may fail closed even earlier on the second `type`
        # before reaching `press return`, which is strictly safer.
        if expected == 'press return (button "Delete selected")':
            assert asked in ([expected], ['type "tube.com" (button "Delete selected")'])
        else:
            assert asked == [expected]
    else:
        assert asked


def test_repeat_skipped_type_never_lets_preplanned_return_run(monkeypatch):
    lag(monkeypatch)
    # Turn 1 and Turn 2 run the same type so Turn 3's repeat guard skips `type "youtube.com"`
    # after `press return` was already pre-planned and queued at stream time.
    ran, asked = run(
        monkeypatch,
        [],
        [
            'type "youtube.com"\n',
            'type "youtube.com"\n',
            'type "youtube.com"\npress return\ndone "x"\n',
        ],
        focus=BAR,
        on_cmd=report_bar_after_every_line(),
        step_done=0.0,
        delay_s=0.0,
    )
    assert asked == ["press return (the focused element is unknown)"] and "press return" not in ran


def test_search_field_inside_dialog_is_never_carried(monkeypatch):
    lag(monkeypatch)
    dialog_search = dict(role="AXSearchField", title="Search", context="Confirm preferences")
    ran, asked = run(
        monkeypatch,
        [],
        ['type "foo"\npress return\ndone "x"\n'],
        focus=dialog_search,
        step_done=0.0,
    )
    assert asked == ["press return (the focused element is unknown)"] and "press return" not in ran


def test_same_reply_app_switch_to_matching_search_field_asks(monkeypatch):
    lag(monkeypatch)
    search = dict(role="AXSearchField", title="Search")

    async def switch_app(ws, c, ran):
        if c["line"] == 'type "you"':
            state = dict(STATE, frontmost_app="OtherApp", ax_focus=dict(search, after_cmd=c["cmd_id"]))
            await send(ws, "client.state", **state)
            await asyncio.sleep(0.05)

    ran, asked = run(
        monkeypatch,
        [],
        ['type "you"\ntype "tube.com"\npress return\ndone "x"\n'],
        focus=search,
        on_cmd=switch_app,
        step_done=0.0,
        delay_s=0.0,
    )
    assert asked == ["press return (the focused element is unknown)"] and "press return" not in ran
