"""Offline tests for the installed Windows MSI loopback handshake smoke check."""

from __future__ import annotations

import importlib.util
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("installed_brain", ROOT / "scripts/ci/check_installed_brain.py")
assert SPEC is not None and SPEC.loader is not None
smoke = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(smoke)


class FakeStdin:
    def __init__(self) -> None:
        self.closed = False

    def close(self) -> None:
        self.closed = True


class FakeBrain:
    def __init__(self, *, ready: bool = True, stall_graceful: bool = False) -> None:
        self.ready = ready
        self.stall_graceful = stall_graceful
        self.stdin = FakeStdin()
        self.killed = False
        self.wait_timeouts: list[int | float] = []
        self.exit_code: int | None = None

    def poll(self) -> int | None:
        return self.exit_code

    def kill(self) -> None:
        self.killed = True
        self.exit_code = 1

    def wait(self, timeout: int | float) -> int:
        self.wait_timeouts.append(timeout)
        if timeout == 3 and self.stall_graceful and self.exit_code is None:
            raise subprocess.TimeoutExpired(["python.exe"], timeout)
        if self.exit_code is None:
            self.exit_code = 0
        return self.exit_code


@pytest.fixture
def msi_env(monkeypatch, tmp_path):
    state = FakeBrain()
    calls: list[tuple[list[str], dict]] = []
    root = tmp_path / "Program Files" / "Freefall"
    python = root / "brain" / "python" / "python.exe"
    client = root / "bin" / "freefall-windows.exe"
    for f in (python, client):
        f.parent.mkdir(parents=True, exist_ok=True)
        f.touch()
    monkeypatch.setenv("SystemRoot", r"C:\Windows")
    monkeypatch.setenv("OPENAI_API_KEY", "sk-must-not-be-inherited-1234567890")
    monkeypatch.setenv("FREEFALL_OWNER_TOKEN", "0" * 64)
    monkeypatch.setenv("FREEFALL_PROVIDER", "openai:gpt-5.4")
    monkeypatch.setattr(smoke, "unused_port", lambda: 49152)

    def start(args, **kwargs):
        calls.append((args, kwargs))
        home = Path(kwargs["env"]["USERPROFILE"])
        if state.ready:
            control = home / ".freefall" / "control-49152.json"
            control.parent.mkdir(parents=True, exist_ok=True)
            control.touch()
            kwargs["stdout"].write("brain listening on ws://127.0.0.1:49152/v1/session (provider=fake:demo)\n")
            kwargs["stdout"].flush()
        return state

    monkeypatch.setattr(smoke.subprocess, "Popen", start)
    return root, state, calls


def test_installed_fake_handshake_uses_isolated_env_and_graceful_shutdown(msi_env, monkeypatch):
    root, state, calls = msi_env

    def run(args, **kwargs):
        calls.append((args, kwargs))
        return subprocess.CompletedProcess(args, 0, "session s_abc123 with freefall/0.2\n", "")

    monkeypatch.setattr(smoke.subprocess, "run", run)
    smoke.check(root)

    assert state.stdin.closed
    assert not state.killed
    assert state.wait_timeouts == [3]
    ((brain_cmd, brain_kw), (client_cmd, client_kw)) = calls
    assert brain_cmd[:6] == [str(root / "brain/python/python.exe"), "-I", "-B", "-m", "freefall.cli", "serve"]
    assert brain_cmd[brain_cmd.index("--host") + 1] == "127.0.0.1"
    assert brain_cmd[brain_cmd.index("--provider") + 1] == "fake:demo"
    assert brain_cmd[brain_cmd.index("--decider") + 1] == "local"
    assert client_cmd == [
        str(root / "bin/freefall-windows.exe"),
        "--fake",
        "--brain",
        "ws://127.0.0.1:49152/v1/session",
    ]

    b_env = brain_kw["env"]
    c_env = client_kw["env"]
    assert b_env["FREEFALL_EXIT_WITH_APP"] == "1"
    assert "FREEFALL_EXIT_WITH_APP" not in c_env
    assert not {"OPENAI_API_KEY", "FREEFALL_PROVIDER", "FREEFALL_OWNER_TOKEN"} & b_env.keys()
    assert not {"OPENAI_API_KEY", "FREEFALL_PROVIDER", "FREEFALL_OWNER_TOKEN"} & c_env.keys()
    assert not Path(b_env["USERPROFILE"]).exists(), "scratch profile must be removed"


@pytest.mark.parametrize(
    ("stdout", "stderr", "code"),
    [
        ("", "error: missing VCRUNTIME140.dll", 1),
        ("unexpected line\n", "error: handshake failed", 0),
        ("session s_abc123 with freefall/0.2\n", "error: exited non-zero", 3),
    ],
)
def test_client_failure_surfaces_redacted_stderr_and_stops_brain(msi_env, monkeypatch, stdout, stderr, code):
    root, brain, _ = msi_env
    secret_stderr = (
        f"{stderr} Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig "
        f"Authorization: Basic dXNlcjpwYXNz "
        f"sk-secretvalue123456 AIzaSyD1234567890abcdefghijk token={'a' * 64}"
    )
    monkeypatch.setattr(
        smoke.subprocess,
        "run",
        lambda args, **_: subprocess.CompletedProcess(args, code, stdout, secret_stderr),
    )
    with pytest.raises(RuntimeError) as exc_info:
        smoke.check(root)
    msg = str(exc_info.value)
    assert "connection-only handshake" in msg
    assert "client stderr:" in msg
    assert "brain output:" in msg
    for leaked in (
        "eyJhbGciOiJIUzI1NiJ9",
        "dXNlcjpwYXNz",
        "sk-secretvalue123456",
        "AIzaSyD1234567890abcdefghijk",
        "a" * 64,
    ):
        assert leaked not in msg, f"secret leaked: {leaked}"
    assert "<redacted>" in msg
    assert brain.stdin.closed


def test_redaction_preserves_normal_session_and_path_diagnostics():
    line = r"session s_4bb42b44bb92464f9bee94013b5a1c47 with freefall/0.2 at C:\Program Files\Freefall"
    assert smoke.redact_diagnostics(line) == line
    json_payload = '{"authorization": "Bearer jwt-top-secret", "token": "my-secret-value", "password": "hunter2"}'
    redacted = smoke.redact_diagnostics(json_payload)
    for leaked in ("jwt-top-secret", "my-secret-value", "hunter2"):
        assert leaked not in redacted, f"JSON secret leaked: {leaked}"
    assert "<redacted>" in redacted


def test_wait_for_ready_reports_exit_at_deadline_boundary(tmp_path, monkeypatch):
    brain = FakeBrain(ready=False)
    log_path = tmp_path / "brain.log"
    log_path.write_text("ImportError: missing _overlapped.pyd\n", encoding="utf-8")
    ticks = iter((0.0, 0.0, 21.0))
    monkeypatch.setattr(smoke, "monotonic", lambda: next(ticks))

    def mark_dead(_seconds: float) -> None:
        brain.exit_code = 1

    monkeypatch.setattr(smoke, "sleep", mark_dead)
    with pytest.raises(RuntimeError, match=r"(?s)exited before starting \(exit 1\).*missing _overlapped\.pyd"):
        smoke.wait_for_ready(brain, tmp_path / "missing.json", log_path, "brain listening")


def test_main_exit_codes_for_usage_success_and_error(monkeypatch, tmp_path):
    monkeypatch.setattr(smoke.sys, "platform", "linux")
    monkeypatch.setattr(smoke.sys, "argv", ["check_installed_brain.py", str(tmp_path)])
    assert smoke.main() == 2

    monkeypatch.setattr(smoke.sys, "platform", "win32")
    monkeypatch.setattr(smoke, "check", lambda _p: None)
    assert smoke.main() == 0

    def boom(_p: Path) -> None:
        raise RuntimeError("boom")

    monkeypatch.setattr(smoke, "check", boom)
    assert smoke.main() == 1


def test_brain_crash_during_handshake_is_reported_distinctly(msi_env, monkeypatch):
    root, brain, _ = msi_env

    def run(args, **_):
        brain.exit_code = 9
        return subprocess.CompletedProcess(args, 0, "session s_abc123 with freefall/0.2\n", "")

    monkeypatch.setattr(smoke.subprocess, "run", run)
    with pytest.raises(RuntimeError, match=r"installed brain exited unexpectedly during handshake \(exit 9\)"):
        smoke.check(root)


def test_stop_brain_ignores_kill_oserror_and_never_masks_primary_error(msi_env, monkeypatch):
    root, brain, _ = msi_env
    brain.stall_graceful = True

    def failing_kill() -> None:
        raise PermissionError("WinError 5: process already exited")

    brain.kill = failing_kill  # type: ignore[method-assign]
    monkeypatch.setattr(
        smoke.subprocess,
        "run",
        lambda args, **_: subprocess.CompletedProcess(args, 1, "", "primary client failure"),
    )
    with pytest.raises(RuntimeError, match="primary client failure"):
        smoke.check(root)


def test_port_collision_exhaustion_fails_cleanly_after_max_attempts(monkeypatch, tmp_path):
    root = tmp_path / "Freefall"
    (root / "brain/python").mkdir(parents=True)
    (root / "bin").mkdir(parents=True)
    (root / "brain/python/python.exe").touch()
    (root / "bin/freefall-windows.exe").touch()
    monkeypatch.setenv("SystemRoot", r"C:\Windows")
    ports = iter([49152, 49153, 49154])
    monkeypatch.setattr(smoke, "unused_port", lambda: next(ports))

    def start(args, **kwargs):
        b = FakeBrain(ready=False)
        b.exit_code = 2
        kwargs["stdout"].write("error: port is already in use\n")
        kwargs["stdout"].flush()
        return b

    monkeypatch.setattr(smoke.subprocess, "Popen", start)
    with pytest.raises(RuntimeError, match="3 consecutive attempts"):
        smoke.check(root)


def test_client_timeout_decodes_bytes_stderr_and_force_kills_stalled_brain(msi_env, monkeypatch):
    root, brain, _ = msi_env
    brain.stall_graceful = True

    def hang(args, **kw):
        raise subprocess.TimeoutExpired(args, kw["timeout"], output=b"partial out", stderr=b"stuck on connect")

    monkeypatch.setattr(smoke.subprocess, "run", hang)
    with pytest.raises(RuntimeError) as exc_info:
        smoke.check(root)
    msg = str(exc_info.value)
    assert "handshake timed out" in msg
    assert "stuck on connect" in msg
    assert "partial out" in msg
    assert brain.stdin.closed and brain.killed and brain.wait_timeouts == [3, 5]


def test_port_collision_retries_on_fresh_port(monkeypatch, tmp_path):
    root = tmp_path / "Freefall"
    (root / "brain/python").mkdir(parents=True)
    (root / "bin").mkdir(parents=True)
    (root / "brain/python/python.exe").touch()
    (root / "bin/freefall-windows.exe").touch()
    monkeypatch.setenv("SystemRoot", r"C:\Windows")

    ports = iter([49152, 49153])
    monkeypatch.setattr(smoke, "unused_port", lambda: next(ports))
    seen_ports: list[str] = []

    def start(args, **kwargs):
        port = args[args.index("--port") + 1]
        seen_ports.append(port)
        b = FakeBrain(ready=port == "49153")
        if port == "49152":
            b.exit_code = 2
            kwargs["stdout"].write("error: port 49152 is already in use\n")
            kwargs["stdout"].flush()
        else:
            kwargs["stdout"].write("brain listening on ws://127.0.0.1:49153/v1/session (provider=fake:demo)\n")
            kwargs["stdout"].flush()
        return b

    monkeypatch.setattr(smoke.subprocess, "Popen", start)
    monkeypatch.setattr(
        smoke.subprocess,
        "run",
        lambda args, **_: subprocess.CompletedProcess(args, 0, "session s2 with freefall-brain/0.2.0\n", ""),
    )
    smoke.check(root)
    assert seen_ports == ["49152", "49153"]


def test_brain_that_never_binds_is_not_probed(msi_env, monkeypatch):
    root, brain, _ = msi_env
    brain.ready = False
    clock = iter((0.0, 0.0, 21.0))
    monkeypatch.setattr(smoke, "monotonic", lambda: next(clock))
    monkeypatch.setattr(smoke, "sleep", lambda _: None)
    monkeypatch.setattr(smoke.subprocess, "run", lambda *_a, **_kw: pytest.fail("client started before readiness"))
    with pytest.raises(RuntimeError, match="did not start before deadline"):
        smoke.check(root)
    assert brain.stdin.closed


def test_msi_uninstall_is_in_finally_after_readiness():
    script = (ROOT / "clients/windows/packaging/check-msi.ps1").read_text(encoding="utf-8")
    smoke_call = script.index("check_installed_brain.py")
    remove = script.index('Invoke-Msiexec @("/x"')
    assert smoke_call < remove and "} finally {" in script[smoke_call:remove]
    assert "-AllowAbsent:(-not $Installed)" in script
    assert "get-filehash -algorithm sha256" in script.lower()
    assert "machine PATH still has $BinDir after uninstall" in script
    assert '@("freefall.cmd", "freefall-brain.cmd")' in script
    assert '@("freefall.exe", "freefall-brain.exe", "freefall-windows.exe")' in script
