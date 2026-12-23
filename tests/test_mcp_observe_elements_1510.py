"""Offline tests for accessibility element tables in MCP freefall_observe (#1510)."""

from __future__ import annotations

import asyncio
import json
from unittest.mock import AsyncMock

import pytest

from freefall.config import Config
from freefall.mcp import build
from freefall.server.session import Session
from freefall.types import Frame


class _DirectBridge:
    def __init__(self, session: Session):
        self.session = session

    async def call(self, op: str, **args):
        return await self.session.call(op, **args)

    async def close(self):
        return None


def test_mcp_observe_includes_element_table_and_protects_password_fields():
    async def run():
        s = Session(Config(provider="fake:demo", decider="local"), AsyncMock())
        s.local = False
        s.target_app = "Notepad"
        s.mode = "background"
        s.modes = {"background", "dry-run"}
        s.capabilities = {"ax.elements"}
        s.ring.push(Frame(b"\xff\xd8\xff\xd9", 800, 600, 1.0, seq=1))
        s.elements.receive(
            {
                "table": "t1",
                "frame_seq": 1,
                "frame": [800, 600],
                "elements": [
                    {"n": 1, "role": "text_field", "label": "Name", "x": 100, "y": 40, "w": 200, "h": 30},
                    {"n": 2, "role": "button", "label": "Save", "x": 320, "y": 40, "w": 80, "h": 30},
                    {"n": 3, "role": "password_field", "x": 100, "y": 90, "w": 200, "h": 30},
                ],
            }
        )

        server = build(bridge=_DirectBridge(s))
        blocks = await server.call_tool("freefall_observe", {})
        content = blocks[0] if isinstance(blocks, tuple) else blocks
        payload = json.loads(content[0].text)

        assert payload["seq"] == 1
        assert payload["mode"] == "background"
        assert "elements" in payload
        assert any('#1 text_field "Name"' in line for line in payload["elements"])
        assert any('#2 button "Save"' in line for line in payload["elements"])
        assert any("#3 password_field" in line for line in payload["elements"])

    asyncio.run(run())


def test_mcp_observe_omits_elements_without_target_app_and_respects_frames_held():
    async def run():
        s = Session(Config(provider="fake:demo", decider="local"), AsyncMock())
        s.local = False
        s.target_app = None
        s.ring.push(Frame(b"\xff\xd8\xff\xd9", 800, 600, 1.0, seq=1))
        out = await s.call("observe")
        assert "elements" not in out

        # With frames_held active, observe fails closed.
        s.target_app = "Notepad"
        s.note_frames_held("password dialog")
        with pytest.raises(ValueError, match="not sending the screen"):
            await s.call("observe")

    asyncio.run(run())
