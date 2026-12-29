"""Direction words in a spoken target: part of a control's own name when they
tell names apart ("Move Left" next to "Move Right"), else where it is."""

import itertools

import pytest

from freefall.live.resolve import match_ax


def el(title, x, y, role="AXButton", **kw):
    return dict(role=role, title=title, x=x, y=y, w=60, h=20, **kw)


def pick(target, *cands):
    """The same control whatever order the client lists them in."""
    got = {tuple(sorted(match_ax(target, list(p))[0].items())) for p in itertools.permutations(cands)}
    assert len(got) == 1, got
    return dict(got.pop())


SIDE_BY_SIDE = ((10, 50), (200, 50))
STACKED = ((10, 50), (10, 200))


@pytest.mark.parametrize("places", [SIDE_BY_SIDE, STACKED, SIDE_BY_SIDE[::-1], STACKED[::-1]])
@pytest.mark.parametrize(
    "pair", [("Move Left", "Move Right"), ("Align Top", "Align Bottom"), ("Show Header", "Show Footer")]
)
def test_a_direction_word_in_the_name_picks_that_name(places, pair):
    a, b = el(pair[0], *places[0]), el(pair[1], *places[1])
    assert pick(f"{pair[0]} button", a, b) == a
    assert pick(f"the {pair[1].lower()} button", a, b) == b


@pytest.mark.parametrize("word,left", [("left", True), ("right", False)])
def test_same_names_are_told_apart_by_position(word, left):
    a, b = el("Save", 10, 50), el("Save", 300, 50)
    assert pick(f"the {word} Save button", a, b) == (a if left else b)


@pytest.mark.parametrize("word,top", [("top", True), ("bottom", False)])
def test_same_names_stacked(word, top):
    a, b = el("Save", 10, 50), el("Save", 10, 300)
    assert pick(f"the {word} Save button", a, b) == (a if top else b)


def test_right_sidebar_is_on_the_right():
    a, b = el("Mousepads", 10, 80, role="AXLink"), el("Mousepads", 900, 80, role="AXLink")
    assert pick("Mousepads link in right sidebar", a, b) == b
    assert pick("Mousepads link in the left sidebar", a, b) == a
    assert pick("Mousepads link in the sidebar", a, b) == a


def test_a_name_and_a_position_together():
    a, b, other = el("Move Right", 10, 50), el("Move Right", 300, 50), el("Move Left", 150, 50)
    assert pick("the left Move Right button", a, b, other) == a


def test_a_longer_name_with_the_word_does_not_beat_an_exact_one():
    a, b = el("Save", 10, 50), el("Save", 300, 50)
    assert pick("the left Save button", a, b, el("Save Left Panel", 500, 50)) == a


def test_the_direction_word_may_be_the_whole_name():
    a, b = el("(Top)", 10, 50), el("Bottom", 10, 300)
    assert pick("(Top) button", a, b) == a


def test_an_ordinal_counts_only_controls_with_that_name():
    a, b, other = el("Move Right", 100, 50), el("Move Right", 100, 100), el("Move Left", 10, 50)
    assert pick("second Move Right button", a, b, other) == b
