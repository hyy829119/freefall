"""Live asks which control the user means when nothing they said tells them apart.

It used to click the one higher on screen. Synthetic accessibility rows and a
fake session: no screen, no input, no network.
"""

import asyncio

import pytest

from freefall.live.resolve import Found, Resolver


def row(title, x, y, w=60, h=24, role="AXButton", **k):
    return dict(role=role, title=title, x=x, y=y, w=w, h=h, **k)


def find(target, rows):
    async def query():
        return rows

    return asyncio.run(Resolver(query, None, lambda: None).find(target, wait_s=0))


def asks(result):
    """Neither a control to click nor "not found": a question for the user."""
    return result is not None and not isinstance(result, Found)


SAVES = [row("Save", 10, 10), row("Save", 300, 10)]


def test_identical_buttons_ask_and_name_both():
    f = find("the Save button", SAVES)
    assert asks(f)
    assert "AXButton 'Save' at 10,10" in f.message and "at 300,10" in f.message and "Ask the user" in f.message


@pytest.mark.parametrize(
    "target, x",
    [("the right Save button", 330), ("the left Save button", 40), ("the second Save button", 330)],
)
def test_what_the_user_says_settles_it(target, x):
    assert find(target, SAVES).x == x


def test_a_direction_that_does_not_separate_them_still_asks():
    column = [row("Save", 300, 10), row("Save", 300, 90), row("Save", 10, 50)]
    assert asks(find("the right Save button", column))
    assert find("the bottom Save button", column).y == 102


def test_a_counted_name_skips_the_longer_one_between():
    rows = [row("Save As…", 10, 10), row("Save", 10, 50), row("Save", 10, 90)]
    assert find("the second Save button", rows).y == 102


def test_an_open_dialog_and_a_better_name_still_win():
    assert find("the Save button", [*SAVES, row("Save", 100, 200, layer="sheet")]).y == 212
    assert find("the Save button", [row("Save As…", 10, 10), row("Save", 300, 10)]).x == 330


def test_one_control_listed_twice_is_one_control():
    assert isinstance(find("the Save button", [row("Save", 10, 10), row("Save", 12, 12, 56, 20)]), Found)


@pytest.mark.parametrize("broken", [dict(x=None), dict(w=None), dict(role=["AXButton"])])
def test_a_row_without_a_place_is_skipped_but_never_counted_past(broken):
    rows = [row("Save", 10, 10), row("Save", 10, 50) | broken, row("Save", 10, 90)]
    assert asks(find("the second Save button", rows))
    assert find("the Save button", rows[:2]).y == 22


def test_live_does_not_click_and_tells_the_model_to_ask():
    from freefall.live.agent import LiveAgent

    async def query():
        return SAVES

    async def run():
        agent = object.__new__(LiveAgent)
        agent.resolver, agent.refs = Resolver(query, None, lambda: None), {}
        return await agent._resolve_line('click @"the Save button"')

    line, error = asyncio.run(run())
    assert line is None and "Ask the user which one" in error
