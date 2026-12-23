"""Pointer lanes: a fast model that does the mouse work for one instruction.

The planner (any provider) writes `point "Click the Search button"`. The brain
hands the instruction to the configured pointer, which watches the target
frame and returns ordinary command lines (move, click, double, drag, scroll).
Each line goes through the safety gate and the client like any other.

    pointer = ""                                          off (default)
    pointer = "dexter"                                    dexter-server at FREEFALL_DEXTER_URL
    pointer = "dexter:ws://host:8765/ws"                  dexter-server at that URL
    pointer = "grounding"                                 vision grounder from config `grounder`
    pointer = "grounding:local:holo3.1:4b"                on-device GGUF model via managed llama-server
    pointer = "grounding:vllm:ByteDance-Seed/UI-TARS-1.5-7B"  dedicated GUI grounding provider
"""

from __future__ import annotations

from collections.abc import Awaitable, Callable
from typing import Protocol

from ..config import Config, split_spec
from .dexter import DexterPointer, PointerError, PointResult, check_url, cleartext_remote
from .grounding import GroundingPointer

__all__ = [
    "Pointer",
    "PointResult",
    "PointerError",
    "GroundingPointer",
    "get_pointer",
    "pointer_url",
    "grounding_spec",
    "pointer_requires_private",
    "guard_for",
]


class Pointer(Protocol):
    name: str

    async def point(
        self,
        instruction: str,
        *,
        frames,
        dispatch: Callable[[str], Awaitable[bool]],
        should_stop: Callable[[], bool] = ...,
    ) -> PointResult: ...


def pointer_requires_private(spec: str) -> bool:
    """True for backends that only accept target-app Private capture (Dexter)."""
    vendor, _ = split_spec(spec or "")
    return vendor == "dexter"


def pointer_url(spec: str, cfg: Config) -> str:
    vendor, rest = split_spec(spec)
    if vendor != "dexter":
        raise PointerError(
            f"unknown pointer {spec!r} (use dexter, dexter:ws://host:port/ws, or grounding:<provider:model>)"
        )
    url = rest or cfg.dexter_url
    if not url:
        raise PointerError("pointer dexter needs FREEFALL_DEXTER_URL (for example ws://127.0.0.1:8770/ws)")
    check_url(url)
    if cleartext_remote(url) and not cfg.dexter_allow_cleartext:
        raise PointerError(
            f"{url} would send app frames to another host unencrypted. Use wss:// or an SSH tunnel to a "
            "127.0.0.1 port, or set FREEFALL_DEXTER_ALLOW_CLEARTEXT=1 on a network you trust"
        )
    return url


def grounding_spec(spec: str, cfg: Config) -> str:
    """Resolve and validate a `grounding`, `grounding:local:<id>`, or `grounding:<vendor:model>` spec."""
    from ..providers import VENDORS
    from . import local_grounding

    vendor, rest = split_spec(spec)
    if vendor != "grounding":
        raise PointerError(f"not a grounding pointer spec: {spec!r}")
    target = (rest or cfg.grounder or "").strip()
    if not target:
        raise PointerError(
            "pointer grounding needs a provider spec (for example "
            "FREEFALL_POINTER=grounding:local:holo3.1:4b or grounding:vllm:ByteDance-Seed/UI-TARS-1.5-7B)"
        )
    target_vendor, target_model = split_spec(target)
    if target_vendor == "local":
        try:
            canon = local_grounding.canonical_spec(target_model or local_grounding.DEFAULT)
        except local_grounding.LocalGroundingError as exc:
            raise PointerError(str(exc)) from exc
        return f"local:{canon}"
    if VENDORS.get(target_vendor) is None:
        raise PointerError(f"unknown provider vendor {target_vendor!r}; known: {', '.join(sorted(VENDORS))}")
    if not target_model and target_vendor not in ("fake", "chatgpt", "codex"):
        raise PointerError(f"provider spec {target!r} needs a model, e.g. {target_vendor}:<model>")
    try:
        cfg.base_url(target_vendor)
    except ValueError as exc:
        raise PointerError(str(exc)) from exc
    return target


def guard_for(cfg: Config) -> Callable[[bytes], None] | None:
    """privacy.check against cfg.pointer_guard_box, or None when unset."""
    if not cfg.pointer_guard_box:
        return None
    try:
        x0, y0, x1, y1 = (int(v) for v in cfg.pointer_guard_box.split(","))
    except ValueError as exc:
        raise PointerError("pointer_guard_box must be x0,y0,x1,y1") from exc
    from ..privacy import check

    return lambda jpeg: check(jpeg, (x0, y0, x1, y1))


def get_pointer(spec: str, cfg: Config) -> Pointer | None:
    if not spec or spec.strip().lower() in ("off", "none"):
        return None
    vendor, _ = split_spec(spec)
    if vendor == "grounding":
        from ..providers import get_provider
        from . import local_grounding

        target = grounding_spec(spec, cfg)
        target_vendor, target_model = split_spec(target)
        if target_vendor == "local":
            if not local_grounding.installed(target_model):
                raise PointerError(
                    f"local grounding model {target_model!r} is not downloaded yet "
                    f"(run `freefall grounding-model install {target_model}` or download in Settings > Models)"
                )
            if not local_grounding.runtime_available():
                raise PointerError(
                    "llama-server runtime is not installed yet (click Auto setup in Settings > Models "
                    "or set FREEFALL_LLAMA_SERVER)"
                )
            provider = local_grounding.LocalGroundingProvider(target_model, cfg)
        else:
            try:
                provider = get_provider(target, cfg)
            except Exception as exc:
                raise PointerError(str(exc)) from exc
        return GroundingPointer(
            provider,
            spec=target,
            space=cfg.pointer_grounding_space,
            max_seconds=cfg.pointer_max_seconds,
            refine=cfg.pointer_grounding_refine,
            guard=guard_for(cfg),
        )
    from .. import __version__

    return DexterPointer(
        pointer_url(spec, cfg),
        key=cfg.api_key("dexter"),
        max_seconds=cfg.pointer_max_seconds,
        max_presses=cfg.pointer_max_presses,
        guard=guard_for(cfg),
        package_version=f"freefall-{__version__}",
    )
