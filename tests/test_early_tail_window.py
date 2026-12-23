"""take() reused the early transcript without checking the trailing partial
window (< one analysis window) held in _rest. Speech in that tail never reached
a window, so the transcript could not cover it — the caller must transcribe
the full recording instead. A snapshot taken after those bytes (a fast tail
inside the pause) must not re-transcribe them either: the window grid skips
bytes the snapshot already covered, and take() checks only what it does not
cover."""

import array
import asyncio
import math

import pytest

from freefall.audio.early import EarlyTranscriber
from freefall.audio.stt import FakeSTT

VOICE = (8192).to_bytes(2, "little", signed=True)
SILENCE = b"\x00\x00"


def sine(ms, rate, amp=8192):
    n = int(rate * ms / 1000)
    return array.array("h", (int(amp * math.sin(2 * math.pi * 220 * i / rate)) for i in range(n))).tobytes()


def tone(ms, dbfs, rate=24000, hz=200):
    # A sine whose RMS is `dbfs` (200 Hz: whole periods in every 30 ms window).
    amp = 32768 * 10 ** (dbfs / 20) * math.sqrt(2)
    n = rate * ms // 1000
    return b"".join(
        int(amp * math.sin(2 * math.pi * hz * i / rate)).to_bytes(2, "little", signed=True) for i in range(n)
    )


def test_take_falls_back_when_the_tail_window_holds_speech():
    async def run():
        e = EarlyTranscriber(FakeSTT("open"), 24000)
        audio = VOICE * 7200 + SILENCE * 7200
        e.feed(audio, audio)
        e.feed(VOICE * 480, audio + VOICE * 480)
        return await e.take()

    assert asyncio.run(run()) is None


def test_take_still_reuses_the_transcript_when_the_tail_is_silent():
    async def run():
        e = EarlyTranscriber(FakeSTT("open"), 24000)
        audio = VOICE * 7200 + SILENCE * 7200
        e.feed(audio, audio)
        e.feed(SILENCE * 480, audio + SILENCE * 480)
        return await e.take()

    assert asyncio.run(run()) == "open"


class CountingSTT:
    """Transcribes like a real recognizer: one call per request, a short text."""

    def __init__(self):
        self.calls = []

    async def transcribe(self, pcm, rate):
        self.calls.append(len(pcm))
        return "hello"


def test_a_snapshot_after_the_tail_does_not_retranscribe_it():
    # 20 ms packets at 24 kHz: the snapshot starts after the last 10 ms of
    # speech is already in the recording, so no window judged it. The early
    # run covers it; the caller transcribes the whole recording once.
    async def run():
        rate = 24000
        stt = CountingSTT()
        e = EarlyTranscriber(stt, rate)
        # First 30 ms window boundary reaching `e.pause_ms` (210 ms for 200 ms default, 270 ms for 250 ms).
        pause_boundary_s = (((e.pause_ms + 29) // 30) * 30) / 1000.0
        pcm = sine(300, rate) + SILENCE * int(rate * pause_boundary_s) + sine(10, rate)
        step = rate * 20 // 1000 * 2
        audio = bytearray()
        for i in range(0, len(pcm), step):
            chunk = pcm[i : i + step]
            audio.extend(chunk)
            e.feed(chunk, bytes(audio))
            await asyncio.sleep(0)
        text = await e.take()
        return text, stt.calls, len(pcm)

    text, calls, total = asyncio.run(run())
    assert text == "hello"
    assert calls == [total]


# One fresh transcriber (and its snapshot) per packet size: a take() consumes the snapshot, so a
# later size in a shared loop would return None without a pending transcript to reject — the
# isolation is what makes each assertion about take()'s remainder check itself.
@pytest.mark.parametrize("ms", [10, 20, 30, 40])
def test_a_soft_tone_after_the_snapshot_drops_the_transcript(ms):
    # A tone below the voice threshold but above quiet (RMS -48 dBFS) after the snapshot:
    # take() must return None so the caller transcribes the whole recording.
    async def run():
        e = EarlyTranscriber(FakeSTT("open"), 24000)
        audio = VOICE * 7200 + SILENCE * 7200
        e.feed(audio, audio)
        e.feed(tone(ms, -48), audio + tone(ms, -48))
        return await e.take()

    assert asyncio.run(run()) is None


@pytest.mark.parametrize("ms", [10, 20, 30, 40])
def test_silence_of_the_same_length_after_the_snapshot_keeps_the_transcript(ms):
    async def run():
        e = EarlyTranscriber(FakeSTT("open"), 24000)
        audio = VOICE * 7200 + SILENCE * 7200
        e.feed(audio, audio)
        e.feed(SILENCE * (24000 * ms // 1000), audio + SILENCE * (24000 * ms // 1000))
        return await e.take()

    assert asyncio.run(run()) == "open"
