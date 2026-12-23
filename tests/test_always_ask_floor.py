"""Offline tests for the always-ask safety floor (credentials, signatures, payments)."""

from __future__ import annotations

import asyncio

import pytest

from brain_host import as_brain_host
from freefall.commands import parse_line
from freefall.decide.fake import FakeDecider
from freefall.safety.gate import SafetyGate, always_ask_kind


def _verdict(
    line: str,
    *,
    targets=(),
    under: str = "",
    context: str = "",
    confirmations: bool = False,
    platform: str | None = None,
):
    gate = SafetyGate(decider=FakeDecider({"risk": 0.0}), confirmations=confirmations, platform=platform)
    cmd = parse_line(line)
    assessed = asyncio.run(gate.assess(cmd, None, context=context, under=under, targets=targets))
    return gate.ordered_verdict(cmd, assessed)


@pytest.mark.parametrize(
    ("label", "expected_kind"),
    [
        ("Pay $49.99", "payment"),
        ("立即支付", "payment"),
        ("确认付款", "payment"),
        ("提交订单", "payment"),
        ("Buy now", "payment"),
        ("Checkout", "payment"),
        ("¥199", "payment"),
        ("Card number", "payment"),
        ("银行卡号", "payment"),
        ("转账", "payment"),
        ("Sign document", "signature"),
        ("电子签名", "signature"),
        ("确认签署", "signature"),
        ("Password", "credentials"),
        ("Enter PIN", "credentials"),
        ("短信验证码", "credentials"),
        ("立即登录", "credentials"),
    ],
)
def test_always_ask_still_confirms_with_confirmations_off(label: str, expected_kind: str):
    assert always_ask_kind(label) == expected_kind
    el = {"role": "button", "title": label}
    v = _verdict("click 100 100", targets=[el], confirmations=False)
    assert v.action == "confirm", (label, v)
    assert v.always_ask is True
    assert expected_kind in v.reason


def test_always_ask_blocks_typing_into_payment_or_credential_field_with_confirmations_off():
    for field_name in ("Card number", "CVV", "密码", "验证码", "签名"):
        el = {"role": "field", "title": field_name}
        v = _verdict('type "123456"', targets=[el], confirmations=False)
        assert v.action == "confirm" and v.always_ask is True, (field_name, v)


def test_always_ask_catches_mouse_drag_in_signing_task():
    v = _verdict("drag 100 200 300 250", context="Task: 请在合同底部手写签名", confirmations=False)
    assert v.action == "confirm" and v.always_ask is True and "signature" in v.reason

    # Ordinary drag in a non-signing task stays allowed with confirmations off.
    v_ok = _verdict("drag 100 200 300 250", context="Task: move the window right", confirmations=False)
    assert v_ok.action == "allow"


def test_always_ask_does_not_false_positive_on_exclusions_or_cancel_buttons():
    for safe in (
        "Forgot password?",
        "Show password",
        "忘记密码",
        "显示密码",
        "退出登录",
        "个性签名",
        "邮件签名",
        "Check out our new blog post",
        "git checkout main",
        "Pin to top",
        "Search",
    ):
        assert always_ask_kind(safe) == "", safe

    # Backing out of a payment dialog is allowed even with confirmations off,
    # including when `under` also mentions the dialog title.
    for cancel_label in ("Cancel", "取消"):
        el = {"role": "button", "title": cancel_label, "dialog": "确认支付 ¥99.00"}
        v = _verdict(
            "click 50 50",
            targets=[el],
            under=f'button "{cancel_label}" in dialog "确认支付 ¥99.00"',
            confirmations=False,
        )
        assert v.action == "allow", (cancel_label, v)

    # Confirming inside a payment dialog MUST ask even when the button itself is just "OK"/"确定".
    ok_el = {"role": "button", "title": "确定", "dialog": "确认支付 ¥99.00"}
    v_pay = _verdict("click 50 50", targets=[ok_el], confirmations=False)
    assert v_pay.action == "confirm" and v_pay.always_ask is True


def test_always_ask_survives_rule_check_confirm_shortcuts_and_multiline_text(monkeypatch):
    """Rule-check confirms (multiline text, send combos) must NOT bypass always_ask
    when confirmations=False."""
    as_brain_host(monkeypatch, "windows")
    card_el = {"role": "field", "title": "Card number"}
    v_ml = _verdict('type "4111111111111111\\n"', targets=[card_el], confirmations=False, platform="windows")
    assert v_ml.action == "confirm" and v_ml.always_ask is True

    pay_el = {"role": "button", "title": "确定", "dialog": "确认支付 ¥99.00"}
    v_combo = _verdict("press ctrl+return", targets=[pay_el], confirmations=False, platform="windows")
    assert v_combo.action == "confirm" and v_combo.always_ask is True

    # Mouse drag when editing a WeChat/email profile bio ("个性签名") is NOT a contract signature.
    v_bio = _verdict("drag 100 200 300 200", context="Task: 修改微信个性签名", confirmations=False, platform="windows")
    assert v_bio.action == "allow"

    # Chinese red-packet / auto-debit controls always ask.
    for label in ("发红包", "确认扣款", "Agree and sign", "Proceed to check out"):
        assert always_ask_kind(label) != "", label
