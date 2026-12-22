"""What a push-to-talk recording asks for, before anything is planned.

  heard_speech(pcm, rate)   False for silence: nothing is transcribed (or sent
                            to a cloud speech service) for a recording without
                            a single loud enough moment
  clean_transcript(text)    drops the non-speech tags speech-to-text writes for
                            noise ("[BLANK_AUDIO]", "(coughing)", "[gunshot]", "♪")
  is_stop(text)             True when the whole utterance is a stop word
                            ("stop", "arrête", "توقف" ...): the session stops
                            the running task instead of starting a new one

Stop words are whole utterances only, so "stop the timer" stays a task.
"""

from __future__ import annotations

import re
import unicodedata

from .vad import rms_dbfs

# Quieter than this in every 30 ms window: digital or near silence. Far below
# speech from any microphone (about -40 to -15 dBFS), so a quiet speaker
# still gets through; a noisy room does too and is left to the transcript check.
SILENCE_DBFS = -55.0
_WINDOW_S = 0.03


def heard_speech(pcm: bytes, rate: int) -> bool:
    step = max(2, int(rate * _WINDOW_S) * 2)
    return any(rms_dbfs(pcm[i : i + step]) > SILENCE_DBFS for i in range(0, len(pcm), step))


# [BLANK_AUDIO], [ Silence ], (coughs), (music), *laughs*, ♪ ... ♪
_TAGS = re.compile(r"\[[^\]]*\]|\([^)]*\)|\*[^*]*\*|[♪♫]+")


def clean_transcript(text: str) -> str:
    """The spoken words only; "" when the transcript holds nothing but noise tags."""
    words = _TAGS.sub(" ", text or "")
    if not any(unicodedata.category(ch)[0] in "LN" for ch in words):
        return ""
    return " ".join(words.split())


def _norm(text: str) -> str:
    """Lower case, no punctuation except ' and -, no combining marks (Arabic
    short vowels, decomposed accents), single spaces."""
    s = unicodedata.normalize("NFD", text.replace("’", "'").lower())
    s = "".join(
        " " if unicodedata.category(ch)[0] == "P" and ch not in "'-" else ch
        for ch in s
        if unicodedata.category(ch) != "Mn"
    )
    return " ".join(s.split()).strip(" '-")


_STOP_WORDS = {
    # English
    "stop",
    "stop it",
    "stop now",
    "stop that",
    "stop stop",
    "cancel",
    "cancel that",
    "cancel it",
    "abort",
    "halt",
    "never mind",
    "nevermind",
    "freeze",
    # French
    "arrête",
    "arrete",
    "arrêtez",
    "arretez",
    "arrête-toi",
    "arrête toi",
    "arrête ça",
    "stoppe",
    "annule",
    "annuler",
    # Spanish, Portuguese
    "para",
    "pare",
    "detente",
    "alto",
    "cancela",
    "basta",
    "parar",
    # German
    "stopp",
    "abbrechen",
    "aufhören",
    "hör auf",
    # Arabic (with and without the article and hamza forms)
    "توقف",
    "وقف",
    "قف",
    "أوقف",
    "اوقف",
    "كفى",
    "إلغاء",
    "الغاء",
    "ألغ",
    "الغ",
    # Hindi, Chinese, Japanese, Korean, Russian
    "रुको",
    "बंद करो",
    "रुक जाओ",
    "停",
    "停止",
    "停下",
    "别动",
    "取消",
    "止めて",
    "やめて",
    "ストップ",
    "止まれ",
    "멈춰",
    "그만",
    "정지",
    "стоп",
    "остановись",
    "хватит",
    "отмена",
}
_STOP_WORDS = {_norm(w) for w in _STOP_WORDS}
_POLITE = r"hey|ok|okay|please|freefall|s'il te plait|por favor|bitte|من فضلك"
_LEAD = re.compile(rf"^(?:(?:{_POLITE})\s+)+")
_TRAIL = re.compile(rf"(?:\s+(?:{_POLITE}))+$")


def is_stop(text: str) -> bool:
    s = _norm(clean_transcript(text))
    s = _TRAIL.sub("", _LEAD.sub("", s)).strip()
    if s in _STOP_WORDS:
        return True
    # Repeated stop words ("stop, stop", "stop stop stop stop", "停停停停停", "停止停止停止停止停止")
    # must always trigger the emergency stop instead of being dropped as repetition loops.
    parts = s.split()
    if len(parts) >= 2 and len(set(parts)) == 1 and parts[0] in _STOP_WORDS:
        return True
    if len(s) >= 2 and len(set(s)) == 1 and s[0] in _STOP_WORDS:
        return True
    compact = s.replace(" ", "")
    if len(compact) >= 4:
        for w in _STOP_WORDS:
            if (
                len(w) >= 2
                and len(compact) > len(w)
                and len(compact) % len(w) == 0
                and compact == w * (len(compact) // len(w))
            ):
                return True
    return False


# High-precision Whisper / ASR silent-audio outro hallucinations (never
# overlapping with real desktop commands or short acknowledgments).
_HALLUCINATION_EXACT = {
    _norm(p)
    for p in (
        # Chinese video/subtitle outros
        "感谢观看",
        "谢谢观看",
        "感谢收看",
        "谢谢收看",
        "感谢聆听",
        "谢谢聆听",
        "请点赞订阅",
        "点赞订阅",
        "欢迎订阅",
        "订阅我的频道",
        "请订阅我的频道",
        "请订阅频道",
        "订阅频道",
        "点赞关注",
        "点赞收藏",
        "一键三连",
        "感谢您的观看",
        "谢谢您的观看",
        "感谢大家的观看",
        "谢谢大家的观看",
        "感谢收听",
        "谢谢收听",
        "下期再见",
        "我们下期再见",
        "字幕由社区提供",
        # English video/subtitle outros
        "thank you for watching",
        "thanks for watching",
        "thank you so much for watching",
        "thanks for listening",
        "thank you for listening",
        "please subscribe",
        "please like and subscribe",
        "like and subscribe",
        "subscribe to my channel",
        "dont forget to subscribe",
        "don't forget to subscribe",
        "see you in the next video",
        "subtitles by the amara org community",
        "captions by the amara org community",
        "amara org",
    )
}

# Unambiguous subtitle/attribution hallucination substrings emitted on silence.
_HALLUCINATION_ATTR = (
    "请不吝点赞",
    "订阅转发",
    "打赏支持明镜",
    "明镜与点点",
    "字幕由",
    "字幕制作",
    "amara.org",
    "amara org",
    "subtitles by",
    "captions by",
    "transcribed by",
)

# Explicit dictation commands whose payload should never be dropped as a loop.
_DICTATION_LEAD = re.compile(
    r"^(?:type\s+|输入[\s，,：:]|在当前(?:界面|窗口|页面)输入|帮我输入)",
    re.I,
)

# Non-digit 1..6 character unit repeated >= 5 consecutive times (ASR decode loop).
_REPEAT_UNIT = re.compile(r"([^\d]{1,6})\1{4,}")


def is_hallucination(text: str) -> bool:
    """True when `text` is a known Whisper/ASR silent-audio outro hallucination."""
    cleaned = clean_transcript(text)
    if not cleaned:
        return False
    norm = _norm(cleaned)
    if norm in _HALLUCINATION_EXACT:
        return True
    low = cleaned.casefold()
    return any(marker in low for marker in _HALLUCINATION_ATTR)


def is_repetition_loop(text: str) -> bool:
    """True when `text` is an ASR decode repetition loop (e.g. '啊啊啊啊啊啊啊啊').

    Never flags short utterances (< 8 non-punctuation chars), pure digit sequences
    (PINs, phone numbers, counts), or explicit dictation prefixes.
    """
    cleaned = clean_transcript(text)
    if not cleaned or _DICTATION_LEAD.match(cleaned.lstrip()):
        return False
    compact = "".join(ch for ch in cleaned.casefold() if unicodedata.category(ch)[0] in "LN")
    if len(compact) < 8 or compact.isdigit():
        return False
    non_digits = [ch for ch in compact if not ch.isdigit()]
    if len(non_digits) >= 8:
        top = max(non_digits.count(ch) for ch in set(non_digits))
        if top / len(compact) >= 0.75:
            return True
    return bool(_REPEAT_UNIT.search(compact))


def guard_transcript(text: str) -> tuple[str, str | None]:
    """Clean `text` and reject empty noise, ASR hallucinations, and decode loops.

    Emergency stop utterances always bypass hallucination/repetition filtering so
    a panicked user repeating "stop" or "停停停停停" always halts the agent.

    Returns `(cleaned_text, None)` on pass, or `("", reason)` where `reason` is
    `"empty"`, `"hallucination"`, or `"repetition"`.
    """
    cleaned = clean_transcript(text)
    if not cleaned:
        return "", "empty"
    if is_stop(cleaned):
        return cleaned, None
    if is_hallucination(cleaned):
        return "", "hallucination"
    if is_repetition_loop(cleaned):
        return "", "repetition"
    return cleaned, None
