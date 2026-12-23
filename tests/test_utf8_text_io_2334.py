"""Regression tests for explicit UTF-8 text I/O on non-UTF-8 Windows locales (#2334)."""

from __future__ import annotations

import ast
import subprocess
import sys
from pathlib import Path
from unittest.mock import Mock

from freefall.providers import chatgpt

ROOT = Path(__file__).resolve().parents[1]


def _missing_encoding_sites(directory: Path) -> list[str]:
    missing: list[str] = []
    for path in sorted(directory.rglob("*.py")):
        src = path.read_text(encoding="utf-8")
        tree = ast.parse(src, filename=str(path))
        for node in ast.walk(tree):
            if not isinstance(node, ast.Call):
                continue
            fn = node.func
            name = fn.id if isinstance(fn, ast.Name) else (fn.attr if isinstance(fn, ast.Attribute) else "")
            if name not in ("open", "read_text", "write_text"):
                continue
            kw = {k.arg for k in node.keywords}
            if "encoding" in kw:
                continue
            if name == "read_text" and len(node.args) >= 1:
                continue  # importlib.metadata.distribution().read_text("INSTALLER")
            if name == "open":
                mode = None
                if len(node.args) >= 2 and isinstance(node.args[1], ast.Constant):
                    mode = node.args[1].value
                if isinstance(fn, ast.Attribute) and len(node.args) >= 1 and isinstance(node.args[0], ast.Constant):
                    mode = node.args[0].value
                for k in node.keywords:
                    if k.arg == "mode" and isinstance(k.value, ast.Constant):
                        mode = k.value.value
                if isinstance(mode, str) and "b" in mode:
                    continue
                if (
                    isinstance(fn, ast.Attribute)
                    and isinstance(fn.value, ast.Name)
                    and fn.value.id
                    in (
                        "Image",
                        "os",
                        "webbrowser",
                        "tarfile",
                        "gzip",
                        "wave",
                        "shelve",
                        "dbm",
                        "mmap",
                        "zf",
                    )
                ):
                    continue
            missing.append(f"{path.relative_to(ROOT)}:{node.lineno} ({name})")
    return missing


def test_runtime_and_ci_scripts_specify_encoding_on_all_text_io():
    assert _missing_encoding_sites(ROOT / "src/freefall") == []
    assert _missing_encoding_sites(ROOT / "scripts/ci") == []


def test_chatgpt_subprocess_run_uses_utf8_with_replace(monkeypatch):
    captured: dict = {}

    def fake_run(argv, **kwargs):
        captured["argv"] = argv
        captured["kwargs"] = kwargs
        return Mock(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(subprocess, "run", fake_run)
    chatgpt._run(["codex", "login", "status"])
    assert captured["kwargs"].get("text") is True
    assert captured["kwargs"].get("encoding") == "utf-8"
    assert captured["kwargs"].get("errors") == "replace"


def test_overlay_limit_check_raises_no_encoding_or_resource_warning():
    code = (
        "from pathlib import Path; "
        's = Path("app/Sources/FreefallCore/CompanionNotice.swift").read_text(encoding="utf-8"); '
        'assert "public static let limit = 40" in s'
    )
    res = subprocess.run(
        [
            sys.executable,
            "-X",
            "warn_default_encoding",
            "-W",
            "error::EncodingWarning",
            "-W",
            "error::ResourceWarning",
            "-c",
            code,
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    assert res.returncode == 0, res.stderr
