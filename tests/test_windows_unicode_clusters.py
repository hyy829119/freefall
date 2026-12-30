"""Offline tests for multi-codepoint grapheme cluster dispatch on Windows (#3626, #3609)."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from freefall.act.events import OSEvent, grapheme_clusters, type_chunks
from freefall.act.windows import KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, WindowsBackend


class _FakeWindowsBackend(WindowsBackend):
    def __init__(self) -> None:
        self._user32 = SimpleNamespace()
        self.dispatched: list[list[tuple[int, int]]] = []

    def _dispatch(self, inputs) -> None:
        batch = [(inp.ki.wScan, inp.ki.dwFlags) for inp in inputs]
        self.dispatched.append(batch)


@pytest.mark.parametrize(
    "text",
    [
        "\U0001f600",  # 😀
        "\U0001f468\u200d\U0001f4bb",  # 👨‍💻 ZWJ sequence
        "\U0001f1ef\U0001f1f4",  # 🇯🇴 flag regional indicator pair
        "\U0001f44d\U0001f3fd",  # 👍🏽 skin tone modifier
        "e\u0301",  # e + combining acute accent
        "1\ufe0f\u20e3",  # 1️⃣ keycap (category Me, combining class 0)
        "\u0915\u093f",  # कि Devanagari spacing mark (category Mc, class 0)
    ],
)
def test_grapheme_cluster_dispatched_in_single_sendinput_call(text: str, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("freefall.act.windows.time.sleep", lambda _: None)
    assert grapheme_clusters(text) == [text]
    backend = _FakeWindowsBackend()

    backend.post(OSEvent("unicode", text=text))

    assert len(backend.dispatched) == 1
    expected_units = [
        int.from_bytes(text.encode("utf-16-le")[i : i + 2], "little")
        for i in range(0, len(text.encode("utf-16-le")), 2)
    ]
    expected_records = []
    for unit in expected_units:
        expected_records.append((unit, KEYEVENTF_UNICODE))
        expected_records.append((unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP))
    assert backend.dispatched[0] == expected_records


def test_type_chunks_never_splits_grapheme_cluster_or_crlf() -> None:
    emoji = "\U0001f468\u200d\U0001f4bb"  # 5 UTF-16 code units
    chunks = type_chunks("a" * 18 + emoji + "b", limit=20)
    assert chunks == ["a" * 18, emoji + "b"]

    crlf_chunks = type_chunks("a" * 19 + "\r\n" + "b", limit=20)
    assert crlf_chunks == ["a" * 19, "\r\nb"]
