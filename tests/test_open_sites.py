"""Offline tests for well-known site fallback on instant `open <name>` (`open_sites.py`)."""

from __future__ import annotations

import asyncio

import pytest

from freefall.open_sites import SITES, site_for
from test_server import client, send, until


@pytest.mark.parametrize(
    "raw, expected",
    [
        ("YouTube", "https://youtube.com"),
        ("the GitHub website", "https://github.com"),
        ("  gmail  ", "https://mail.google.com"),
        ('"Google Drive"', "https://drive.google.com"),
        ("Reddit site", "https://reddit.com"),
        ("wikipedia web site", "https://wikipedia.org"),
        ("unknown-app-name", None),
        ("example.com/path", None),
        ("", None),
    ],
)
def test_site_for_curated_table_only(raw, expected):
    assert site_for(raw) == expected
    assert all(url.startswith("https://") for url in SITES.values())


def test_instant_open_not_found_opens_curated_site_in_background_but_not_private(monkeypatch):
    from brain_host import as_brain_host

    as_brain_host(monkeypatch, "macos")

    async def run(private: bool):
        kw = dict(target_app="FixtureApp", capture_mode="app") if private else {}
        async with client("background", platform="macos", **kw) as (ws, s):
            await send(ws, "input.text.append", text="open Reddit")
            first = (await until(ws, "computer.commands"))["cmds"][0]
            assert first["line"] == 'open "Reddit"'
            await send(
                ws,
                "computer.command.results",
                results=[dict(cmd_id=first["cmd_id"], ok=False, error="open_not_found: Reddit")],
            )
            if private:
                ev = await until(ws, "task.updated", state="stopped")
                assert ev["state"] == "stopped"
                return [first["line"]]
            second = (await until(ws, "computer.commands"))["cmds"][0]
            assert second["line"] == 'open "https://reddit.com"'
            await send(ws, "computer.command.results", results=[dict(cmd_id=second["cmd_id"], ok=True)])
            await until(ws, "task.updated", state="done")
            return [first["line"], second["line"]]

    assert asyncio.run(run(private=False)) == ['open "Reddit"', 'open "https://reddit.com"']
    assert asyncio.run(run(private=True)) == ['open "Reddit"']
