"""Append-only KV-cache-friendly rolling context, privacy-safe RAM recall, and motion frame compaction.

Three core mechanisms designed for Freefall's single-model System 1 (fast) + System 2 (post-action
low-think reflection) loop:
1. `RollingMemory`: keeps Message 0 (`system_prompt`) byte-for-byte immutable and appends alternating
   `user -> assistant` turns without 1-by-1 left-shifting. When estimated tokens exceed
   `evict_high_ratio` (default 90% of input budget), hysteresis block compaction drops oldest
   middle `(user, assistant)` pairs down to `evict_target_ratio` (default 50%) and inserts ONE
   compact timestamped summary pair — zero extra LLM calls, preserving prefix caching.
   Also provides zero-pollution `messages_with_ephemeral_user()` for probes and lossless
   `commit_interrupted()` when the user interrupts mid-turn.
2. `InMemoryRecallStore`: pure RAM ring buffer storing sanitized action summaries and already
   password-masked frames for System 2 on-demand `recall_history` queries. Never writes screenshots
   to disk and is cleared at task end.
3. `compact_motion_frame()` / `sample_motion_frames()`: compacts intermediate trajectory / recalled
   frames to 640 px (JPEG quality 50) while keeping the final live frame at full resolution for
   exact coordinate grounding.
"""

from __future__ import annotations

import math
import re
import shlex
import time
from dataclasses import dataclass, field
from io import BytesIO
from typing import Any, Sequence

from ..providers.base import Message
from ..types import Frame

_INT_RANGE_RE = re.compile(r"^(\d+)\s*(?:-|\.\.)\s*(\d+)$")
_BOILERPLATE_PREFIXES = (
    "Reply with command lines",
    "Return strict JSON",
    "Critically verify from the screenshot",
    "Timestamp:",
)


def estimate_text_tokens(text: str) -> int:
    """Fast CJK-aware token estimate for budget tracking (stdlib only)."""
    if not text:
        return 0
    cjk = sum(1 for ch in text if "\u4e00" <= ch <= "\u9fff")
    other = len(text) - cjk
    return max(1, math.ceil(cjk * 1.2 + other / 4.0) + 4)


def compact_motion_frame(frame: Frame, *, max_edge: int = 640, jpeg_quality: int = 50) -> Frame:
    """Return an in-memory downscaled copy of an intermediate trajectory/recalled frame.

    Preserves `seq`, `t`, `display`, `changed`, `meta`, and `label`. Falls back cleanly to
    the original frame when bytes are synthetic/un-decodable (offline unit tests) or already
    within `max_edge`.
    """
    if max_edge <= 0 or max(frame.width, frame.height) <= max_edge:
        return frame
    try:
        from PIL import Image

        with Image.open(BytesIO(frame.jpeg)) as raw_im:
            im = raw_im.convert("RGB")
            w, h = im.size
            if max(w, h) <= max_edge:
                return frame
            scale = max_edge / float(max(w, h))
            nw = max(1, int(round(w * scale)))
            nh = max(1, int(round(h * scale)))
            im = im.resize((nw, nh), Image.Resampling.LANCZOS)
            buf = BytesIO()
            im.save(buf, format="JPEG", quality=jpeg_quality)
            return Frame(
                jpeg=buf.getvalue(),
                width=nw,
                height=nh,
                t=frame.t,
                seq=frame.seq,
                display=frame.display,
                changed=frame.changed,
                meta=dict(frame.meta),
                label=frame.label,
            )
    except Exception:
        return frame


def sample_motion_frames(
    frames: Sequence[Frame],
    *,
    max_frames: int = 4,
    intermediate_max_edge: int = 640,
    intermediate_quality: int = 50,
) -> list[Frame]:
    """Select up to `max_frames` chronological frames with resolution tiering.

    Intermediate trajectory frames are compacted to `intermediate_max_edge` to save ~4x
    vision tokens, while the final live frame stays at full resolution for coordinate accuracy.
    """
    if not frames or max_frames <= 0:
        return []
    if len(frames) == 1 or max_frames == 1:
        return [frames[-1]]
    if len(frames) <= max_frames:
        picked = list(frames)
    else:
        n = len(frames)
        indices = [round(i * (n - 1) / (max_frames - 1)) for i in range(max_frames)]
        seen: set[int] = set()
        picked = []
        for idx in indices:
            if idx not in seen:
                seen.add(idx)
                picked.append(frames[idx])
    out = [
        compact_motion_frame(fr, max_edge=intermediate_max_edge, jpeg_quality=intermediate_quality)
        for fr in picked[:-1]
    ]
    out.append(picked[-1])
    return out


def _compact_turn_snippet(turn: MemoryTurn) -> str:
    """Single compact timestamped line summarizing one evicted turn (text only)."""
    lines = [ln.strip() for ln in turn.text.splitlines() if ln.strip()]
    keep = [ln for ln in lines if not ln.startswith(_BOILERPLATE_PREFIXES)]
    body = " | ".join(keep) if keep else turn.text.strip()
    body = re.sub(r"\s+", " ", body)
    if len(body) > 180:
        body = body[:177] + "..."
    tag_note = f" [{turn.tag}]" if turn.tag else ""
    return f"- ({turn.role}{tag_note}): {body}"


@dataclass
class MemoryTurn:
    role: str  # "user" | "assistant"
    text: str
    tag: str = ""
    ts: float = field(default_factory=time.monotonic)
    pinned: bool = False


class RollingMemory:
    """Append-only multi-turn conversation buffer with hysteresis block compaction."""

    def __init__(
        self,
        system_prompt: str = "",
        *,
        max_tokens: int = 32_768,
        reserve_output_tokens: int = 2_048,
        evict_high_ratio: float = 0.90,
        evict_target_ratio: float = 0.50,
        max_summary_chars: int = 2_800,
    ):
        self.system_prompt = system_prompt
        self._configured_max_tokens = max(4_096, int(max_tokens))
        self._effective_max_tokens = self._configured_max_tokens
        self.reserve_output_tokens = max(256, int(reserve_output_tokens))
        self.evict_high_ratio = evict_high_ratio
        self.evict_target_ratio = evict_target_ratio
        self.max_summary_chars = max(400, int(max_summary_chars))
        self._turns: list[MemoryTurn] = []
        self._archived_lines: list[str] = []
        self._evicted_turns: int = 0
        self._eviction_events: int = 0
        self._prefix_epoch: int = 0

    @property
    def effective_max_tokens(self) -> int:
        return self._effective_max_tokens

    @property
    def input_budget(self) -> int:
        return max(1_024, self._effective_max_tokens - self.reserve_output_tokens)

    @property
    def prefix_epoch(self) -> int:
        return self._prefix_epoch

    def set_server_max_model_len(self, server_max_len: int | None) -> int:
        """Auto-clamp context budget when the server advertises a smaller `max_model_len`."""
        if isinstance(server_max_len, int) and server_max_len >= 4_096:
            new_limit = min(self._configured_max_tokens, server_max_len)
            if new_limit != self._effective_max_tokens:
                self._effective_max_tokens = new_limit
                if self._turns:
                    self._maybe_block_compact()
        return self._effective_max_tokens

    def set_system_prompt(self, prompt: str) -> bool:
        """Set Message 0 only when byte-for-byte changed, preserving KV prefix cache."""
        if prompt == self.system_prompt:
            return False
        self.system_prompt = prompt
        if self._turns:
            self._prefix_epoch += 1
        return True

    def clear(self) -> None:
        had_state = bool(self._turns or self._archived_lines)
        self._turns.clear()
        self._archived_lines.clear()
        self._evicted_turns = 0
        self._eviction_events = 0
        if had_state:
            self._prefix_epoch += 1

    def _pinned_end(self) -> int:
        idx = 0
        max_pin = max(0, len(self._turns) - 2)
        while idx < max_pin and self._turns[idx].pinned:
            idx += 2 if (idx + 1 < max_pin and self._turns[idx + 1].role == "assistant") else 1
        return idx

    def append_user(self, text: str, *, tag: str = "", pinned: bool = False) -> bool:
        """Append a user turn preserving strict `user -> assistant` alternation.

        Returns True when hysteresis block compaction ran.
        """
        if self._turns and self._turns[-1].role == "user":
            self._turns.append(MemoryTurn(role="assistant", text="# interrupted before reply", tag="interrupted"))
        self._turns.append(MemoryTurn(role="user", text=text, tag=tag, pinned=pinned))
        return self._maybe_block_compact()

    def append_assistant(self, text: str, *, tag: str = "") -> None:
        """Append an assistant turn cleanly after the pending user turn."""
        if not self._turns or self._turns[-1].role != "user":
            return
        self._turns.append(MemoryTurn(role="assistant", text=text, tag=tag))

    def append_pair(self, user_text: str, assistant_text: str, *, tag: str = "", pinned: bool = False) -> bool:
        """Append one completed `(user, assistant)` exchange and compact only above high watermark."""
        evicted = self.append_user(user_text, tag=tag, pinned=pinned)
        self.append_assistant(assistant_text, tag=f"{tag}_reply" if tag else "")
        return evicted

    def commit_interrupted(
        self,
        executed_lines: Sequence[str],
        *,
        user_summary: str = "",
        reason: str = "interrupted by user",
        tag: str = "interrupted",
    ) -> str:
        """Lossless interrupt commit: persist ONLY commands that actually ran before interruption.

        Ensures the next turn knows what already ran without repeating completed steps or breaking
        strict `user -> assistant` alternation / KV-cache prefix alignment.
        """
        clean = [ln.strip() for ln in executed_lines if str(ln).strip()]
        reply = "\n".join(clean) + f"\n# {reason}" if clean else f"# {reason} before any action executed"
        if self._turns and self._turns[-1].role == "user":
            self._turns.append(MemoryTurn(role="assistant", text=reply, tag=tag))
        elif user_summary:
            self.append_pair(user_summary, reply, tag=tag)
        return reply

    def _build_compaction_pair(self) -> list[MemoryTurn]:
        kept: list[str] = []
        used = 0
        for line in reversed(self._archived_lines):
            if used + len(line) + 1 > self.max_summary_chars and kept:
                break
            kept.append(line)
            used += len(line) + 1
        kept.reverse()
        summary = (
            "[ARCHIVED MEMORY SUMMARY — older middle turns compacted to preserve KV-cache window budget]\n"
            + "\n".join(kept)
        )
        return [
            MemoryTurn(role="user", text=summary, tag="compaction_summary_user"),
            MemoryTurn(
                role="assistant",
                text="Acknowledged archived summary. Continuing with full awareness of earlier steps.",
                tag="compaction_summary_assistant",
            ),
        ]

    def _maybe_block_compact(self) -> bool:
        sys_tok = estimate_text_tokens(self.system_prompt)
        total = sys_tok + sum(estimate_text_tokens(t.text) for t in self._turns)
        high_limit = int(self.input_budget * self.evict_high_ratio)
        target_limit = int(self.input_budget * self.evict_target_ratio)
        if total <= high_limit:
            return False

        pin_end = self._pinned_end()
        old_summary: list[MemoryTurn] = []
        if (
            pin_end + 1 < len(self._turns)
            and self._turns[pin_end].tag == "compaction_summary_user"
            and self._turns[pin_end + 1].tag == "compaction_summary_assistant"
        ):
            old_summary = self._turns[pin_end : pin_end + 2]
            total -= estimate_text_tokens(old_summary[0].text) + estimate_text_tokens(old_summary[1].text)
            del self._turns[pin_end : pin_end + 2]

        evicted: list[MemoryTurn] = []
        idx = pin_end
        # Never evict the trailing active turn; pop matched (user, assistant) pairs only.
        keep_tail = 1 if self._turns and self._turns[-1].role == "user" else 2
        while total > target_limit and idx + 2 <= len(self._turns) - keep_tail:
            if self._turns[idx].role == "user" and self._turns[idx + 1].role == "assistant":
                pair = self._turns[idx : idx + 2]
                total -= estimate_text_tokens(pair[0].text) + estimate_text_tokens(pair[1].text)
                del self._turns[idx : idx + 2]
                evicted.extend(pair)
            else:
                break

        if not evicted:
            if old_summary:
                # Preserve existing compaction summary if no additional middle pairs could be evicted.
                self._turns[pin_end:pin_end] = old_summary
            return False

        for turn in evicted:
            self._archived_lines.append(_compact_turn_snippet(turn))
        if len(self._archived_lines) > 200:
            self._archived_lines = self._archived_lines[-200:]
        self._turns[pin_end:pin_end] = self._build_compaction_pair()
        self._evicted_turns += len(evicted)
        self._eviction_events += 1
        self._prefix_epoch += 1
        return True

    def messages(self) -> list[Message]:
        """Full committed message list `[system, user, assistant, ...]`."""
        out: list[Message] = [Message("system", self.system_prompt)]
        for turn in self._turns:
            out.append(Message(turn.role, turn.text))
        return out

    def messages_with_ephemeral_user(self, text: str) -> list[Message]:
        """Return messages with a trailing probe WITHOUT mutating rolling memory or KV prefix."""
        out = self.messages()
        if self._turns and self._turns[-1].role == "user":
            out.append(Message("assistant", "# interrupted before reply"))
        out.append(Message("user", text))
        return out

    def stats(self) -> dict[str, Any]:
        sys_tok = estimate_text_tokens(self.system_prompt)
        hist_tok = sum(estimate_text_tokens(t.text) for t in self._turns)
        return {
            "effective_max_tokens": self._effective_max_tokens,
            "input_budget": self.input_budget,
            "estimated_tokens": sys_tok + hist_tok,
            "kept_turns": len(self._turns),
            "evicted_turns": self._evicted_turns,
            "eviction_events": self._eviction_events,
            "prefix_epoch": self._prefix_epoch,
            "has_compaction_summary": any(t.tag == "compaction_summary_user" for t in self._turns),
        }


@dataclass
class RecallRecord:
    turn: int
    frame: Frame
    actions: list[str]
    feedback: list[str] = field(default_factory=list)
    frontmost_app: str = ""


@dataclass
class RecallResult:
    range_desc: str
    keyword: str
    lines: list[str]
    frames: list[Frame]
    total_matched_turns: int

    def format_text(self, max_chars: int = 3_200) -> str:
        header = (
            f"Recalled range: {self.range_desc}"
            + (f" | filter={self.keyword!r}" if self.keyword else "")
            + f" | matched_turns={self.total_matched_turns} | attached_frames={len(self.frames)}"
        )
        if not self.lines:
            return header + "\n(No archived turns matched this range.)"
        body: list[str] = []
        used = len(header) + 1
        for ln in self.lines:
            if used + len(ln) + 1 > max_chars:
                body.append("... (truncated; narrow the turn/seq range)")
                break
            body.append(ln)
            used += len(ln) + 1
        if self.frames:
            seqs = ", ".join(f"seq={f.seq}({f.width}x{f.height})" for f in self.frames)
            body.append(f"[Attached recalled screenshots in chronological order: {seqs}]")
        return header + "\n" + "\n".join(body)


def parse_recall_directive(plan: str) -> dict[str, Any] | None:
    """Parse read-only in-memory `recall_history` directives from System 2's `next_action_plan`.

    Supported forms:
      - `recall_history turns 1-4` / `recall_history turns 1 4 "keyword"`
      - `recall_history seq 2-8` / `recall_history frames 2..8`
      - `recall_history last 3` / `recall_history last 3 "keyword"`
      - `recall_history "keyword"`
    """
    text = (plan or "").strip()
    if not text:
        return None
    first = text.splitlines()[0].strip()
    m = re.match(r"^(?:recall_history|search_history)\b(.*)$", first, re.IGNORECASE)
    if not m:
        return None
    rest = m.group(1).strip()
    if not rest:
        return {"kind": "last", "count": 4, "start": None, "end": None, "keyword": ""}
    try:
        tokens = shlex.split(rest)
    except ValueError:
        tokens = rest.split()
    if not tokens:
        return {"kind": "last", "count": 4, "start": None, "end": None, "keyword": ""}

    head = tokens[0].lower()
    if head == "last" and len(tokens) >= 2:
        num = re.match(r"^(\d+)", tokens[1])
        count = max(1, min(20, int(num.group(1)))) if num else 4
        kw = " ".join(tokens[2:]).strip()
        return {"kind": "last", "count": count, "start": None, "end": None, "keyword": kw}

    if head in ("turn", "turns", "step", "steps", "seq", "frame", "frames") and len(tokens) >= 2:
        kind = "seq" if head in ("seq", "frame", "frames") else "turns"
        m_rng = _INT_RANGE_RE.match(tokens[1])
        if m_rng:
            a, b = int(m_rng.group(1)), int(m_rng.group(2))
            kw = " ".join(tokens[2:]).strip()
            return {"kind": kind, "count": None, "start": min(a, b), "end": max(a, b), "keyword": kw}
        if tokens[1].isdigit():
            a = int(tokens[1])
            idx = 2
            if idx < len(tokens) and tokens[idx].lower() in ("to", "-", "..", "~"):
                idx += 1
            if idx < len(tokens) and tokens[idx].isdigit():
                b = int(tokens[idx])
                kw = " ".join(tokens[idx + 1 :]).strip()
                return {"kind": kind, "count": None, "start": min(a, b), "end": max(a, b), "keyword": kw}
            kw = " ".join(tokens[2:]).strip()
            return {"kind": kind, "count": None, "start": a, "end": a, "keyword": kw}

    return {"kind": "keyword", "count": None, "start": None, "end": None, "keyword": " ".join(tokens).strip()}


class InMemoryRecallStore:
    """Privacy-safe in-memory ring of sanitized turns and already password-masked frames.

    Never writes screenshots to disk; bounded in RAM and cleared when the task finishes.
    """

    def __init__(self, *, max_records: int = 20, max_bytes: int = 4 * 1024 * 1024):
        self._max_records = max(4, int(max_records))
        self._max_bytes = max(256 * 1024, int(max_bytes))
        self._records: list[RecallRecord] = []
        self._total_bytes: int = 0

    def clear(self) -> None:
        self._records.clear()
        self._total_bytes = 0

    def __len__(self) -> int:
        return len(self._records)

    def record(
        self,
        *,
        turn: int,
        frame: Frame,
        actions: Sequence[str],
        feedback: Sequence[str] = (),
        frontmost_app: str = "",
    ) -> None:
        rec = RecallRecord(
            turn=turn,
            frame=frame,
            actions=[str(a) for a in actions if str(a).strip()],
            feedback=[str(fb)[:200] for fb in feedback if str(fb).strip()],
            frontmost_app=frontmost_app[:60] if frontmost_app else "",
        )
        self._records.append(rec)
        self._total_bytes += len(frame.jpeg)
        while len(self._records) > self._max_records or (
            len(self._records) > 1 and self._total_bytes > self._max_bytes
        ):
            dropped = self._records.pop(0)
            self._total_bytes = max(0, self._total_bytes - len(dropped.frame.jpeg))

    def bounds_hint(self) -> str:
        if not self._records:
            return ""
        t0, t1 = self._records[0].turn, self._records[-1].turn
        s0, s1 = self._records[0].frame.seq, self._records[-1].frame.seq
        return (
            f"In-memory task archive: turns {t0}..{t1}, frames seq {s0}..{s1} "
            "(optional System 2 tool in next_action_plan: `recall_history turns A-B` | `recall_history seq A-B` | `recall_history last N`)."
        )

    def recall(self, req: dict[str, Any], *, max_frames: int = 3) -> RecallResult:
        kind = req.get("kind")
        kw = str(req.get("keyword") or "").strip()
        kw_low = kw.lower()

        if kind == "turns" and req.get("start") is not None and req.get("end") is not None:
            a, b = int(req["start"]), int(req["end"])
            matched = [r for r in self._records if a <= r.turn <= b]
            desc = f"turns {a}..{b}"
        elif kind == "seq" and req.get("start") is not None and req.get("end") is not None:
            a, b = int(req["start"]), int(req["end"])
            matched = [r for r in self._records if a <= r.frame.seq <= b]
            desc = f"seq {a}..{b}"
        elif kind == "last":
            cnt = max(1, int(req.get("count") or 4))
            matched = self._records[-cnt:]
            desc = f"last {cnt} turns"
        else:
            matched = list(self._records)
            desc = "all recorded turns"

        if kw_low:
            matched = [
                r
                for r in matched
                if kw_low in " ".join(r.actions).lower()
                or kw_low in " ".join(r.feedback).lower()
                or kw_low in r.frontmost_app.lower()
            ]

        lines: list[str] = []
        frames: list[Frame] = []
        for r in matched:
            app_part = f" [{r.frontmost_app}]" if r.frontmost_app else ""
            acts = "; ".join(r.actions) if r.actions else "(no actions)"
            fb = f" | feedback: {'; '.join(r.feedback)}" if r.feedback else ""
            lines.append(f"- Turn {r.turn} (frame seq={r.frame.seq}){app_part}: {acts}{fb}")
            frames.append(r.frame)

        sampled = sample_motion_frames(frames, max_frames=max_frames, intermediate_max_edge=640)
        return RecallResult(
            range_desc=desc,
            keyword=kw,
            lines=lines,
            frames=sampled,
            total_matched_turns=len(matched),
        )
