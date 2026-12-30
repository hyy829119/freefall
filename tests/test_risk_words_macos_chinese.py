"""The names macOS/Windows UI gives Trash, Erase, Reply, Forward, Submit and
Publish in Chinese ask like their English names do (#2877)."""

from __future__ import annotations

import asyncio

import pytest

from brain_host import as_brain_host
from freefall.commands import parse_line
from freefall.decide import base as q
from freefall.decide.fake import FakeDecider
from freefall.decide.local import LocalDecider, risky
from freefall.elements import parse_table
from freefall.safety.gate import SafetyGate
from test_elements import payload


@pytest.fixture(autouse=True)
def _mac_brain(monkeypatch):
    as_brain_host(monkeypatch, "macos")


def asks(name: str, dialog: str = "") -> bool:
    """A decider that scores every action 0: does pressing this button ask?"""
    el = dict(n=1, role="AXButton", title=name, x=2, y=2, w=24, h=8)
    if dialog:
        el["dialog"] = dialog
    t = parse_table(payload(el))
    gate = SafetyGate(FakeDecider({"risk": 0}), platform="macos")
    return asyncio.run(gate.check(parse_line("press #1", elements=t))).action == "confirm"


MACOS_NAMES = [
    ("Move to Trash", "移到废纸篓", "丟到垃圾桶", "移至垃圾桶"),
    ("Empty Trash", "清倒废纸篓", "清空垃圾桶", "清空垃圾桶"),
    ("Trash", "废纸篓", "垃圾桶", "垃圾桶"),
    ("Erase", "抹掉", None, None),
    ("Erase Mac…", "抹掉Mac…", "清除Mac⋯", "清除Mac⋯"),
    ("Erase Disk…", "抹掉磁盘…", "清除磁碟⋯", "清除磁碟⋯"),
    ("Erase whole disk…", "抹掉整个磁盘…", "清除整個磁碟⋯", "清除整個磁碟⋯"),
    ("Erase Volume Group…", "抹掉宗卷组…", "清除卷宗群組⋯", "清除卷宗群組⋯"),
    ("Erase Junk Mail…", "清除垃圾邮件…", "清除垃圾郵件⋯", "清除垃圾郵件⋯"),
    ("Erase", "擦除", None, None),
    ("Reply", "回复", "回覆", "回覆"),
    ("Reply All", "回复所有人", "全部回覆", "回覆所有人"),
    ("Forward", "转发", "轉寄", "轉寄"),
    ("Forward as Attachment", "作为附件转发", "作為附件轉寄", "作為附件轉寄"),
    ("Submit", None, "送出", "送出"),
    ("Publish…", None, "發佈⋯", "發佈⋯"),
    ("Post", None, "發佈", "發佈"),
    ("Unsubscribe", None, None, "取消訂閲"),
]


@pytest.mark.parametrize("english, hans, hant_tw, hant_hk", MACOS_NAMES)
def test_the_macos_name_asks_in_chinese_as_in_english(english, hans, hant_tw, hant_hk):
    assert asks(english), english
    for name in (hans, hant_tw, hant_hk):
        if name is not None:
            assert asks(name), name


@pytest.mark.parametrize(
    "text",
    [
        "把这个文件移到废纸篓",
        "清倒废纸篓",
        "抹掉这个磁盘",
        "回复这封邮件说我周五到",
        "把这封邮件转发给老板",
        "把這個檔案丟到垃圾桶",
        "回覆這封郵件",
        "轉寄給老闆",
        "送出表單",
        "發佈這篇文章",
        "清除這個磁碟",
        "永久清除所有資料",
        "清除垃圾郵件",
    ],
)
def test_a_request_in_those_words_scores_high_offline(text):
    score = asyncio.run(LocalDecider().decide([q.risk(5)], text=text))[0].score
    assert risky(text) and score == 4.0, text


def test_ok_under_a_chinese_trash_dialog_asks_and_cancel_backs_out():
    dialog = "您确定要将“报告”移到废纸篓吗？"
    assert asks("好", dialog)
    assert not asks("取消", dialog)


@pytest.mark.parametrize(
    "name, dialog",
    [
        ("清除", ""),
        ("清除佇列", ""),
        ("清除搜尋", ""),
        ("清除", "確定要清除「最近的搜尋」嗎？"),
        ("垃圾邮件", ""),
        ("恢复", ""),
        ("转到", ""),
        ("前进", ""),
        ("送达", ""),
        ("发现", ""),
    ],
)
def test_nearby_names_and_clear_do_not_ask(name, dialog):
    assert not risky(name) and not risky(dialog) and not asks(name, dialog), (name, dialog)
