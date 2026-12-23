"""Regression tests for Windows backslash escaping guidance in prompts (#1765)."""

from __future__ import annotations

import json

from freefall.brain.prompt import system_prompt
from freefall.commands import Command, parse_line
from freefall.live.agent import LIVE_PROMPT


def test_planner_and_live_prompts_document_literal_backslash_escape():
    for platform in ("windows", "macos", "linux"):
        prompt = system_prompt(platform=platform)
        assert r"\\ for a literal backslash" in prompt, platform
        assert r'type "C:\\temp\\notes.txt"' in prompt, platform

    assert r"\\ for a literal backslash" in LIVE_PROMPT
    assert r'type "C:\\temp\\notes.txt"' in LIVE_PROMPT


def test_escaped_windows_paths_preserve_backslashes_without_breaking_newlines():
    cmd = parse_line(r'type "C:\\temp\\notes.txt"')
    assert isinstance(cmd, Command)
    assert cmd.args["text"] == r"C:\temp\notes.txt"

    # Live tool calls pass command lines inside JSON strings (four backslashes in JSON -> two in the line -> one typed).
    live_line = json.loads(r'{"lines": ["type \"C:\\\\temp\\\\notes.txt\""]}')["lines"][0]
    live_cmd = parse_line(live_line)
    assert isinstance(live_cmd, Command)
    assert live_cmd.args["text"] == r"C:\temp\notes.txt"

    # Intentional escapes still work unchanged.
    multiline = parse_line(r'type "line1\nline2\tend"')
    assert isinstance(multiline, Command)
    assert multiline.args["text"] == "line1\nline2\tend"
