"""System 2 post-action low-thinking reflector and milestone planner over shared KV-cache memory.

Runs on the SAME vision-language provider & shared append-only `RollingMemory` prefix as System 1
(fast no-CoT execution), invoked ONLY after a fast action burst ends (`done`, cycle/stall,
`escalate`, or burst cap):
1. Critically verifies from the live post-action screenshot whether EVERY part of the user's goal
   is visually complete.
2. When incomplete or stuck, emits a concise structured JSON decision with an ordered milestone
   plan (`next_action_plan`) and alternative strategy for System 1 to execute quickly.
3. Supports read-only in-memory `recall_history` (never arbitrary shell execution — Freefall's
   SafetyGate invariants always apply).
4. Includes automatic no-thinking JSON rescue when a reasoning model exhausts `max_tokens` inside
   `<think>` without emitting JSON content.
"""

from __future__ import annotations

import inspect
import json
import re
import time
from dataclasses import dataclass
from typing import Any, Callable, Sequence

from ..providers.base import Message, Provider
from ..types import Frame
from .memory import RecallResult, RollingMemory

_THINK_TAG_RE = re.compile(r"<think>.*?</think>", re.S | re.IGNORECASE)


class ReflectionInterrupted(Exception):
    """Raised when Esc x2 or user takeover interrupts an in-flight System 2 stream."""


def _as_bool(val: Any, default: bool = False) -> bool:
    if isinstance(val, bool):
        return val
    if isinstance(val, (int, float)):
        return bool(val)
    if isinstance(val, str):
        low = val.strip().lower()
        if low in ("true", "yes", "1"):
            return True
        if low in ("false", "no", "0", ""):
            return False
    return default


@dataclass
class ReflectionDecision:
    task_completed: bool
    should_continue: bool
    next_action_plan: str = ""

    def to_json(self) -> str:
        return json.dumps(
            {
                "task_completed": self.task_completed,
                "should_continue": self.should_continue,
                "next_action_plan": self.next_action_plan,
            },
            ensure_ascii=False,
        )


@dataclass
class ReflectionReport:
    decision: ReflectionDecision
    raw_content: str
    reasoning_tail: str
    elapsed_ms: float
    rescued: bool = False
    evicted_before_call: bool = False
    parse_failed: bool = False


def _extract_json_dict(raw: str) -> dict[str, Any]:
    text = _THINK_TAG_RE.sub("", raw or "").strip()
    if text.startswith("```"):
        text = re.sub(r"^```(?:json)?\s*|\s*```$", "", text, flags=re.IGNORECASE).strip()
    try:
        obj = json.loads(text)
        if isinstance(obj, dict):
            return obj
    except json.JSONDecodeError:
        pass
    decoder = json.JSONDecoder()
    pos = 0
    while (start := text.find("{", pos)) != -1:
        try:
            obj, _ = decoder.raw_decode(text, start)
        except json.JSONDecodeError:
            pos = start + 1
            continue
        if isinstance(obj, dict):
            return obj
        pos = start + 1
    raise ValueError(f"reflection did not return JSON: {raw[:200]!r}")


def parse_reflection_json(raw: str) -> ReflectionDecision:
    """Parse System 2's strict 3-key JSON decision with safe alias handling."""
    obj = _extract_json_dict(raw)
    if "need_continue" in obj and "should_continue" not in obj:
        obj["should_continue"] = obj["need_continue"]
    if "next_step" in obj and "next_action_plan" not in obj:
        obj["next_action_plan"] = obj["next_step"]
    completed = _as_bool(obj.get("task_completed"), default=False)
    should_continue = _as_bool(obj.get("should_continue"), default=not completed)
    if completed:
        should_continue = False
    plan = str(obj.get("next_action_plan") or "").strip()
    return ReflectionDecision(task_completed=completed, should_continue=should_continue, next_action_plan=plan)


def build_reflect_prompt(
    *,
    goal: str,
    turn: int,
    executed_actions: Sequence[str],
    frame: Frame | None,
    space: str = "pixels",
    trigger_reason: str = "",
    loop_note: str = "",
    stale_warning: str = "",
    recall_bounds: str = "",
) -> str:
    """Build the `[MODE: LOW_THINK_REFLECT]` user message on the shared KV prefix."""
    executed_block = "\n".join(f"- {a}" for a in executed_actions) if executed_actions else "- (no actions executed)"
    if frame is not None:
        coord_desc = (
            "0-1000 normalized grid (X, Y in 0..1000)"
            if space == "norm1000"
            else f"pixel coordinates X in 0..{frame.width}, Y in 0..{frame.height}"
        )
        frame_note = f"Latest screenshot: seq={frame.seq} ({frame.width}x{frame.height} px; use {coord_desc})."
    else:
        frame_note = "No screenshot attached."

    parts = [
        "[MODE: LOW_THINK_REFLECT]",
        f"Goal: {goal}",
        f"After turn: {turn}" + (f" (trigger: {trigger_reason})" if trigger_reason else ""),
        "Recent actions executed:",
        executed_block,
        frame_note,
    ]
    if stale_warning:
        parts.append(stale_warning.strip())
    if loop_note:
        parts.append(f"WARNING: {loop_note.strip()}")
    if recall_bounds:
        parts.append(recall_bounds.strip())
    parts.append(
        "Critically verify from the latest screenshot whether EVERY part of the user's goal is truly complete. "
        "Never set task_completed=true if a requested app/tab/edit/close/dialog action has not visually taken effect. "
        "If stuck, looping, or an earlier approach failed, abandon it and prescribe a concrete alternative strategy "
        "(e.g. keyboard shortcut, menu bar, inspect zoom, or different visible control) in an ordered milestone plan. "
        "Output ONLY a single valid JSON object (no markdown fences, no extra prose) with exact keys: "
        '{"task_completed": boolean, "should_continue": boolean, "next_action_plan": string}.'
    )
    return "\n".join(parts)


def build_recall_prompt(*, goal: str, recalled: RecallResult) -> str:
    return (
        "[MODE: LOW_THINK_REFLECT]\n"
        f"Goal: {goal}\n"
        "[RECALLED IN-MEMORY HISTORY]\n"
        f"{recalled.format_text()}\n"
        "Use the recalled operations and attached screenshots above to decide the actual task status, "
        "or write a concrete ordered milestone plan in next_action_plan. "
        "Output ONLY a single valid JSON object with exact keys: task_completed, should_continue, next_action_plan."
    )


async def _collect_stream(
    provider: Provider,
    messages: list[Message],
    images: Sequence[Frame],
    max_tokens: int,
    effort: str,
    *,
    should_stop: Callable[[], bool] | None = None,
) -> tuple[str, str]:
    """Stream one call on `provider` with optional per-call `reasoning_effort` and stop hook."""
    if should_stop is not None and should_stop():
        raise ReflectionInterrupted("stopped before reflection request")
    try:
        params = inspect.signature(provider.stream).parameters
    except (TypeError, ValueError):
        params = {}
    if effort and "reasoning_effort" in params:
        stream = provider.stream(messages, images=images, max_tokens=max_tokens, reasoning_effort=effort)
    else:
        stream = provider.stream(messages, images=images, max_tokens=max_tokens)
    chunks: list[str] = []
    aborted = False
    try:
        async for chunk in stream:
            if should_stop is not None and should_stop():
                aborted = True
                break
            if chunk:
                chunks.append(chunk)
    finally:
        if aborted:
            aclose = getattr(stream, "aclose", None)
            if aclose is not None:
                try:
                    await aclose()
                except Exception:
                    pass
    if aborted or (should_stop is not None and should_stop()):
        raise ReflectionInterrupted("interrupted during reflection stream")
    pt = getattr(provider, "timing", None)
    reasoning_tail = str(getattr(pt, "reasoning_tail", "") or "")
    return "".join(chunks).strip(), reasoning_tail


class PostActionReflector:
    """Runs System 2 low-think verification/planning on the shared provider and rolling memory."""

    def __init__(
        self,
        provider: Provider,
        *,
        effort: str = "low",
        max_tokens: int = 2_048,
        rescue_on_empty: bool = True,
    ):
        self.provider = provider
        self.effort = (effort or "low").strip()
        self.max_tokens = max(256, int(max_tokens))
        self.rescue_on_empty = rescue_on_empty

    async def evaluate(
        self,
        *,
        goal: str,
        turn: int,
        executed_actions: Sequence[str],
        memory: RollingMemory,
        frame: Frame | None,
        space: str = "pixels",
        trigger_reason: str = "",
        loop_note: str = "",
        stale_warning: str = "",
        recall_bounds: str = "",
        should_stop: Callable[[], bool] | None = None,
    ) -> ReflectionReport:
        prompt = build_reflect_prompt(
            goal=goal,
            turn=turn,
            executed_actions=executed_actions,
            frame=frame,
            space=space,
            trigger_reason=trigger_reason,
            loop_note=loop_note,
            stale_warning=stale_warning,
            recall_bounds=recall_bounds,
        )
        images = [frame] if frame is not None else []
        return await self._run_turn(
            prompt=prompt, memory=memory, images=images, tag=f"reflect_turn_{turn}", should_stop=should_stop
        )

    async def evaluate_with_recall(
        self,
        *,
        goal: str,
        turn: int,
        memory: RollingMemory,
        recalled: RecallResult,
        recall_index: int = 1,
        should_stop: Callable[[], bool] | None = None,
    ) -> ReflectionReport:
        prompt = build_recall_prompt(goal=goal, recalled=recalled)
        return await self._run_turn(
            prompt=prompt,
            memory=memory,
            images=recalled.frames,
            tag=f"reflect_recall_{recall_index}_turn_{turn}",
            should_stop=should_stop,
        )

    async def _run_turn(
        self,
        *,
        prompt: str,
        memory: RollingMemory,
        images: Sequence[Frame],
        tag: str,
        should_stop: Callable[[], bool] | None = None,
    ) -> ReflectionReport:
        t0 = time.perf_counter()
        evicted = memory.append_user(prompt, tag=f"{tag}_prompt")
        messages = memory.messages()
        rescued = False
        try:
            content, reasoning_tail = await _collect_stream(
                self.provider,
                messages,
                images,
                self.max_tokens,
                self.effort,
                should_stop=should_stop,
            )
            if not content and reasoning_tail and self.rescue_on_empty:
                # Reasoning exhausted max_tokens inside <think>: rescue strict JSON immediately
                # with thinking disabled (`reasoning_effort="none"`, max_tokens=512).
                # Keep strict user -> assistant -> user role alternation for all providers.
                rescue_msgs = list(messages) + [
                    Message("assistant", f"[Completed reasoning excerpt]\n{reasoning_tail[-2000:]}"),
                    Message(
                        "user",
                        "Output ONLY the final valid JSON object with exact keys: "
                        "task_completed, should_continue, next_action_plan.",
                    ),
                ]
                rescue_text, _ = await _collect_stream(
                    self.provider, rescue_msgs, (), 512, "none", should_stop=should_stop
                )
                if rescue_text:
                    content = rescue_text
                    rescued = True
        except BaseException:
            # Preserve strict user/assistant alternation & KV prefix alignment on cancel/Esc.
            memory.append_assistant(
                ReflectionDecision(False, False, "interrupted by user").to_json(),
                tag=f"{tag}_interrupted",
            )
            raise

        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        parse_failed = False
        try:
            decision = parse_reflection_json(content)
        except Exception as exc:
            parse_failed = True
            if not content and reasoning_tail:
                decision = ReflectionDecision(
                    task_completed=False,
                    should_continue=True,
                    next_action_plan="Inspect the latest screenshot directly and execute the immediate next step.",
                )
            else:
                # Never halt a recoverable task solely on malformed reflector output:
                # let System 1 continue with a concise retry note.
                decision = ReflectionDecision(
                    task_completed=False,
                    should_continue=True,
                    next_action_plan=f"Verify the current screenshot and continue carefully (reflector parse note: {exc}).",
                )

        stored = decision.to_json()
        memory.append_assistant(stored, tag=f"{tag}_reply")
        return ReflectionReport(
            decision=decision,
            raw_content=content or stored,
            reasoning_tail=reasoning_tail,
            elapsed_ms=elapsed_ms,
            rescued=rescued,
            evicted_before_call=evicted,
            parse_failed=parse_failed,
        )
