//! Full-duplex Acoustic Echo Cancellation (NLMS), voice barge-in detection,
//! loopback microphone detection, and PCM resampling (100% OS-neutral).
//!
//! Reference playback audio (from Windows WASAPI loopback and/or `VoicePlayer`)
//! stays strictly in RAM inside a bounded ring buffer and is never written to
//! disk or sent over the network.

use std::collections::VecDeque;

pub const SAMPLE_RATE: u32 = 24_000;
/// Adaptive FIR filter length: 480 taps = 20 ms acoustic impulse window at 24 kHz.
pub const FILTER_TAPS: usize = 480;
/// Maximum buffered playback reference samples (1.0 second at 24 kHz).
const MAX_REF_SAMPLES: usize = SAMPLE_RATE as usize;
/// Normalized LMS adaptation step size.
const NLMS_MU: f32 = 0.25;
/// Regularization floor preventing division by near-zero reference energy.
const NLMS_EPS: f32 = 1e-4;
/// Slight tap leakage prevents weight drift on silent/DC segments.
const NLMS_LEAK: f32 = 0.9997;
/// Reference RMS threshold above which speaker audio is considered active.
const REF_ACTIVE_RMS: f32 = 0.008;
/// Residual RMS threshold above which human speech breakthrough counts as barge-in.
const BARGE_IN_RMS: f32 = 0.045;
/// Consecutive chunks (~80 ms at 40 ms/chunk) required to trigger voice barge-in.
const BARGE_IN_CHUNKS: u8 = 2;

/// True when a Windows capture device name is a virtual loopback / "Stereo Mix"
/// device that records speaker output directly rather than a physical microphone.
pub fn is_loopback_mic_name(name: &str) -> bool {
    let low = name.trim().to_lowercase();
    if low.is_empty() {
        return false;
    }
    const MARKERS: &[&str] = &[
        "stereo mix",
        "立体声混音",
        "what u hear",
        "wave out mix",
        "loopback",
        "vb-audio",
        "cable output",
    ];
    MARKERS.iter().any(|m| low.contains(m))
}

/// Resample interleaved `f32` audio (`-1.0..=1.0`) from `src_rate` / `channels`
/// into 24 kHz mono `f32` samples using linear interpolation.
pub fn resample_to_24k_mono(interleaved: &[f32], src_rate: u32, channels: u16) -> Vec<f32> {
    let ch = usize::from(channels);
    if ch == 0 || src_rate == 0 || interleaved.len() < ch {
        return Vec::new();
    }
    let frames = interleaved.len() / ch;
    let mut mono = Vec::with_capacity(frames);
    let inv_ch = 1.0 / ch as f32;
    for frame in interleaved.chunks_exact(ch) {
        let mut sum = 0.0f32;
        for &s in frame {
            if s.is_finite() {
                sum += s.clamp(-1.0, 1.0);
            }
        }
        mono.push(sum * inv_ch);
    }
    if src_rate == SAMPLE_RATE || mono.len() <= 1 {
        return mono;
    }
    const MAX_RESAMPLED_SAMPLES: usize = SAMPLE_RATE as usize * 10;
    let ratio = src_rate as f64 / SAMPLE_RATE as f64;
    let out_len = ((mono.len() as f64) / ratio)
        .floor()
        .clamp(1.0, MAX_RESAMPLED_SAMPLES as f64) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = mono.get(idx).copied().unwrap_or(0.0);
        let b = mono.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

/// Convert 16-bit signed LE PCM bytes into normalized `-1.0..=1.0` `f32` samples.
pub fn pcm16_to_f32(pcm: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(pcm.len() / 2);
    for pair in pcm.chunks_exact(2) {
        out.push(i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0);
    }
    out
}

/// Convert normalized `f32` samples into 16-bit signed LE PCM bytes with clamping.
pub fn f32_to_pcm16(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clean = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
        let v = (clean * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn slice_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for &s in samples {
        if s.is_finite() {
            let v = f64::from(s);
            sum_sq += v * v;
        }
    }
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Residual echo suppression only engages when the adaptive NLMS filter
/// actually cancelled correlated speaker echo (ERLE >= ~2.8 dB: err_rms < 0.72 * mic_rms).
const ERLE_SUPPRESS_RATIO: f32 = 0.72;
/// Normalized lag-peak cross-correlation threshold confirming real acoustic coupling
/// between speaker playback and the microphone (prevents a long NLMS filter from
/// overfitting uncorrelated headphone music / low-volume audio to cancel human vowels).
const ECHO_CORR_LOCK: f32 = 0.34;
const ECHO_CORR_HOLD: f32 = 0.24;
/// Decimation factor for fast lag-peak acoustic coupling detection (24 kHz -> 6 kHz).
const CORR_DECIM: usize = 4;

/// Privacy-safe numeric statistics for one microphone session's AEC pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AecStats {
    pub chunks: u32,
    pub active_ref_chunks: u32,
    pub correlated_chunks: u32,
    pub attenuated_chunks: u32,
    pub barge_in_count: u32,
}

/// Adaptive Normalized LMS acoustic echo canceller with acoustic-coupling gate,
/// double-talk freeze, and sustained voice barge-in detection.
pub struct AecFilter {
    weights: Vec<f32>,
    /// Mirrored circular delay line (`2 * taps` entries) so `&delay_line[head..head + taps]`
    /// is always a contiguous newest-to-oldest slice with zero per-sample memmove.
    delay_line: Vec<f32>,
    head: usize,
    ref_queue: VecDeque<f32>,
    /// Recent playback reference tail (`taps` samples) for lag-peak cross-correlation.
    ref_hist: Vec<f32>,
    echo_coupled: bool,
    barge_streak: u8,
    stats: AecStats,
}

impl Default for AecFilter {
    fn default() -> Self {
        Self::new(FILTER_TAPS)
    }
}

impl AecFilter {
    pub fn new(taps: usize) -> Self {
        let n = taps.clamp(16, 1024);
        Self {
            weights: vec![0.0; n],
            delay_line: vec![0.0; n * 2],
            head: 0,
            ref_queue: VecDeque::with_capacity(SAMPLE_RATE as usize / 4),
            ref_hist: vec![0.0; n],
            echo_coupled: false,
            barge_streak: 0,
            stats: AecStats::default(),
        }
    }

    /// Clear filter weights, delay line, and queued playback reference.
    pub fn reset(&mut self) {
        self.weights.fill(0.0);
        self.delay_line.fill(0.0);
        self.head = 0;
        self.ref_queue.clear();
        self.ref_hist.fill(0.0);
        self.echo_coupled = false;
        self.barge_streak = 0;
        self.stats = AecStats::default();
    }

    /// Current session AEC diagnostics snapshot.
    pub fn stats(&self) -> AecStats {
        self.stats
    }

    /// Estimate peak normalized cross-correlation between `mic` and `ref_hist || ref_chunk`
    /// over acoustic lags `0..taps` using 4x decimation (~0.03 ms per 40 ms chunk).
    fn max_lag_correlation(&self, mic: &[f32], ref_chunk: &[f32]) -> f32 {
        let taps = self.weights.len();
        let n = mic.len();
        if n < CORR_DECIM * 8 || ref_chunk.len() < n {
            return 0.0;
        }
        let dec_n = n / CORR_DECIM;
        let dec_lags = (taps / CORR_DECIM).max(1);
        let mut mic_d = Vec::with_capacity(dec_n);
        let mut mic_energy = 0.0f64;
        for i in 0..dec_n {
            let v = f64::from(mic[i * CORR_DECIM]);
            mic_d.push(v);
            mic_energy += v * v;
        }
        if mic_energy <= 1e-10 {
            return 0.0;
        }
        let hist_len = self.ref_hist.len();
        let ref_total = dec_lags + dec_n;
        let mut ref_d = Vec::with_capacity(ref_total);
        for d in 0..dec_lags {
            let pos = hist_len.saturating_sub((dec_lags - d) * CORR_DECIM);
            ref_d.push(f64::from(self.ref_hist.get(pos).copied().unwrap_or(0.0)));
        }
        for i in 0..dec_n {
            ref_d.push(f64::from(ref_chunk[i * CORR_DECIM]));
        }

        let mut max_corr = 0.0f64;
        for lag in 0..=dec_lags {
            let start = dec_lags - lag;
            let mut dot = 0.0f64;
            let mut ref_e = 0.0f64;
            for i in 0..dec_n {
                let r = ref_d[start + i];
                dot += mic_d[i] * r;
                ref_e += r * r;
            }
            if ref_e > 1e-10 {
                let c = dot.abs() / (mic_energy * ref_e).sqrt();
                if c > max_corr {
                    max_corr = c;
                }
            }
        }
        max_corr as f32
    }

    fn update_ref_hist(&mut self, ref_chunk: &[f32]) {
        let cap = self.ref_hist.len();
        if ref_chunk.len() >= cap {
            self.ref_hist.copy_from_slice(&ref_chunk[ref_chunk.len() - cap..]);
        } else {
            let keep = cap - ref_chunk.len();
            self.ref_hist.copy_within(ref_chunk.len().., 0);
            self.ref_hist[keep..].copy_from_slice(ref_chunk);
        }
    }

    /// Append 24 kHz mono `f32` playback reference samples into the bounded RAM queue.
    pub fn push_reference_f32(&mut self, samples: &[f32]) {
        for &s in samples {
            let v = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
            if self.ref_queue.len() >= MAX_REF_SAMPLES {
                self.ref_queue.pop_front();
            }
            self.ref_queue.push_back(v);
        }
    }

    /// Append 24 kHz mono PCM16LE playback reference bytes into the bounded RAM queue.
    pub fn push_reference_pcm(&mut self, pcm16: &[u8]) {
        for pair in pcm16.chunks_exact(2) {
            let v = i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0;
            if self.ref_queue.len() >= MAX_REF_SAMPLES {
                self.ref_queue.pop_front();
            }
            self.ref_queue.push_back(v);
        }
    }

    /// Number of queued reference samples awaiting alignment.
    pub fn buffered_ref_samples(&self) -> usize {
        self.ref_queue.len()
    }

    /// Process one 24 kHz mono PCM16LE microphone chunk.
    ///
    /// Returns `(cleaned_pcm16, barge_in)` where `barge_in` is `true` when
    /// sustained near-end human speech breaks through active speaker playback.
    pub fn process_chunk(&mut self, mic_pcm16: &[u8]) -> (Vec<u8>, bool) {
        let even = mic_pcm16.len() - (mic_pcm16.len() % 2);
        if even == 0 {
            return (Vec::new(), false);
        }
        let mic = pcm16_to_f32(&mic_pcm16[..even]);
        let n = mic.len();

        // Pull aligned reference samples; keep latency bounded if loopback ran ahead.
        let max_backlog = n.saturating_mul(4).max(FILTER_TAPS * 2);
        if self.ref_queue.len() > max_backlog {
            let drop_n = self.ref_queue.len() - max_backlog;
            self.ref_queue.drain(..drop_n);
        }
        let mut ref_chunk = vec![0.0f32; n];
        for dst in &mut ref_chunk {
            *dst = self.ref_queue.pop_front().unwrap_or(0.0);
        }

        let ref_rms = slice_rms(&ref_chunk);
        self.stats.chunks = self.stats.chunks.saturating_add(1);
        if ref_rms < REF_ACTIVE_RMS {
            // No active playback reference: keep delay line updated with zeros and
            // pass microphone speech through transparently without coloration.
            self.barge_streak = 0;
            self.echo_coupled = false;
            self.delay_line.fill(0.0);
            self.ref_hist.fill(0.0);
            self.head = 0;
            return (mic_pcm16[..even].to_vec(), false);
        }
        self.stats.active_ref_chunks = self.stats.active_ref_chunks.saturating_add(1);

        let mic_rms = slice_rms(&mic);
        let lag_corr = self.max_lag_correlation(&mic, &ref_chunk);
        self.update_ref_hist(&ref_chunk);
        let corr_thresh = if self.echo_coupled {
            ECHO_CORR_HOLD
        } else {
            ECHO_CORR_LOCK
        };
        let coupled_now = lag_corr >= corr_thresh;
        if coupled_now {
            self.echo_coupled = true;
            self.stats.correlated_chunks = self.stats.correlated_chunks.saturating_add(1);
        } else if !self.echo_coupled {
            // Playback is active digitally (e.g. headphones or muted speakers) with zero
            // measurable acoustic echo in the mic: never run NLMS adaptation against
            // uncorrelated music/video audio so near-end human speech passes 100% untouched.
            for w in &mut self.weights {
                *w *= 0.9;
            }
            let breakthrough = mic_rms > BARGE_IN_RMS && mic_rms > ref_rms * 0.65;
            if breakthrough {
                self.barge_streak = self.barge_streak.saturating_add(1);
            } else {
                self.barge_streak = 0;
            }
            let barge_in = self.barge_streak >= BARGE_IN_CHUNKS;
            if barge_in {
                self.barge_streak = 0;
                self.stats.barge_in_count = self.stats.barge_in_count.saturating_add(1);
            }
            return (mic_pcm16[..even].to_vec(), barge_in);
        }

        // Freeze NLMS weight updates during double-talk (strong near-end speech) or when
        // instantaneous correlation dips below ECHO_CORR_HOLD while already locked.
        let double_talk = mic_rms > ref_rms * 2.2 || !coupled_now;
        let taps = self.weights.len();
        let mut err_buf = Vec::with_capacity(n);
        let mut unstable = false;

        for i in 0..n {
            // Advance circular head backward by 1 and mirror into both halves so
            // `x_slice` is a contiguous `[x(t), x(t-1), ..., x(t-taps+1)]` view.
            self.head = if self.head == 0 { taps - 1 } else { self.head - 1 };
            let r = ref_chunk[i];
            self.delay_line[self.head] = r;
            self.delay_line[self.head + taps] = r;
            let x_slice = &self.delay_line[self.head..self.head + taps];

            let mut pred = 0.0f32;
            let mut norm = NLMS_EPS;
            for (&w, &x) in self.weights.iter().zip(x_slice.iter()) {
                pred += w * x;
                norm += x * x;
            }
            let err = mic[i] - pred;
            if !err.is_finite() || !norm.is_finite() {
                unstable = true;
                break;
            }
            if !double_talk {
                let step = (NLMS_MU * err) / norm;
                for (w, &x) in self.weights.iter_mut().zip(x_slice.iter()) {
                    let next = *w * NLMS_LEAK + step * x;
                    *w = if next.is_finite() { next.clamp(-4.0, 4.0) } else { 0.0 };
                }
            }
            err_buf.push(err.clamp(-1.0, 1.0));
        }

        if unstable {
            self.reset();
            return (mic_pcm16[..even].to_vec(), false);
        }

        let err_rms = slice_rms(&err_buf);
        let breakthrough = err_rms > BARGE_IN_RMS && err_rms > ref_rms * 0.65;
        if breakthrough {
            self.barge_streak = self.barge_streak.saturating_add(1);
        } else {
            self.barge_streak = 0;
        }
        let barge_in = self.barge_streak >= BARGE_IN_CHUNKS;
        if barge_in {
            // Reset streak after emitting barge-in so sustained speech does not
            // spam UI wakeup messages on every 40 ms chunk.
            self.barge_streak = 0;
            self.stats.barge_in_count = self.stats.barge_in_count.saturating_add(1);
        }

        // ERLE-gated residual echo suppression: only attenuate when the adaptive
        // filter actually removed correlated speaker echo (`err_rms < mic_rms * 0.72`).
        // When playback is on headphones or speakers are quiet/muted, `ref` is
        // uncorrelated with `mic` (`err_rms ~= mic_rms`) so near-end speech passes untouched.
        let correlated_echo = mic_rms > 1e-5 && err_rms < mic_rms * ERLE_SUPPRESS_RATIO;
        if correlated_echo && !barge_in && !double_talk && err_rms < ref_rms * 0.50 {
            let gain = if err_rms < ref_rms * 0.25 { 0.15 } else { 0.35 };
            for s in &mut err_buf {
                *s *= gain;
            }
            self.stats.attenuated_chunks = self.stats.attenuated_chunks.saturating_add(1);
        }

        (f32_to_pcm16(&err_buf), barge_in)
    }
}

/// Decision returned by [`ClickToTalkVad::feed_pcm16`] after each microphone chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadDecision {
    /// Keep recording.
    Continue,
    /// Speech was heard and followed by sustained silence: end the utterance now.
    EndOfSpeech,
    /// Post-speech sound stayed flat and well below peak speech (e.g. laptop fan ramped up).
    SteadyNoiseEscape,
    /// No speech was detected for the entire initial listening window.
    NoSpeechTimeout,
    /// Utterance reached the maximum single-turn duration cap and should transcribe cleanly
    /// rather than overflowing the server's audio buffer.
    MaxDuration,
}

impl VadDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::EndOfSpeech => "end_of_speech",
            Self::SteadyNoiseEscape => "steady_noise_escape",
            Self::NoSpeechTimeout => "no_speech_timeout",
            Self::MaxDuration => "max_duration",
        }
    }
}

/// Privacy-safe numeric diagnostics snapshot from [`ClickToTalkVad`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VadSnapshot {
    pub chunks: u32,
    pub elapsed_ms: u64,
    pub speech_ms: u64,
    pub silence_ms: u64,
    pub noise_dbfs: f32,
    pub peak_speech_dbfs: f32,
    pub last_dbfs: f32,
    pub heard_speech: bool,
    pub decision: Option<VadDecision>,
}

/// Format a single privacy-safe diagnostic line for `voice_diag.log` (never contains speech text).
pub fn format_voice_diag_line(
    unix_ts: i64,
    mode: &str,
    stop_reason: &str,
    echo_cancel: bool,
    chunks_sent: u32,
    vad: Option<VadSnapshot>,
) -> String {
    match vad {
        Some(v) => format!(
            "ts={unix_ts} mode={mode} stop={stop_reason} aec={echo_cancel} chunks={chunks_sent} \
             elapsed_ms={} speech_ms={} silence_ms={} heard={} noise_db={:.1} peak_db={:.1} last_db={:.1}",
            v.elapsed_ms, v.speech_ms, v.silence_ms, v.heard_speech, v.noise_dbfs, v.peak_speech_dbfs, v.last_dbfs,
        ),
        None => format!("ts={unix_ts} mode={mode} stop={stop_reason} aec={echo_cancel} chunks={chunks_sent}"),
    }
}

/// Bounded pre-roll ring buffer for continuous local Live listening.
///
/// While waiting for speech onset, keeps only the most recent `PRE_ROLL_CHUNKS`
/// (~600 ms at 40 ms/chunk) in memory and forwards zero silence bytes to the
/// brain. Once `ClickToTalkVad` hears speech onset, flushes the buffered
/// pre-roll in chronological order and passes subsequent chunks straight
/// through so `EarlyTranscriber` keeps full speed without accumulating silence.
pub struct LocalLivePreRoll {
    ring: VecDeque<Vec<u8>>,
    streaming: bool,
}

impl Default for LocalLivePreRoll {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalLivePreRoll {
    pub const PRE_ROLL_CHUNKS: usize = 15;

    pub fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(Self::PRE_ROLL_CHUNKS + 1),
            streaming: false,
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Feed one PCM16 chunk alongside whether `ClickToTalkVad` has heard speech.
    /// Returns zero, one, or flushed pre-roll chunks to forward to the brain.
    pub fn push(&mut self, chunk: Vec<u8>, heard_speech: bool) -> Vec<Vec<u8>> {
        if self.streaming {
            return vec![chunk];
        }
        if heard_speech {
            self.streaming = true;
            let mut out = Vec::with_capacity(self.ring.len() + 1);
            while let Some(c) = self.ring.pop_front() {
                out.push(c);
            }
            out.push(chunk);
            return out;
        }
        if self.ring.len() >= Self::PRE_ROLL_CHUNKS {
            self.ring.pop_front();
        }
        self.ring.push_back(chunk);
        Vec::new()
    }
}

/// Adaptive speech-band endpoint detector for click-to-talk (toggle Mic button) recordings.
///
/// Applies a continuous 1-pole ~100 Hz high-pass filter before measuring chunk
/// energy so DC bias, mains hum, and laptop fan rumble cannot mask speech or keep
/// utterances open. Includes speech-safe initial floor calibration, hysteresis
/// silence hangover, and steady-noise escape when a laptop fan spins up mid-utterance.
pub struct ClickToTalkVad {
    noise_dbfs: f32,
    peak_speech_dbfs: f32,
    last_dbfs: f32,
    chunks: u32,
    elapsed_ms: u64,
    utterance_ms: u64,
    speech_ms: u64,
    pre_onset_gap_ms: u64,
    silence_ms: u64,
    steady_ms: u64,
    steady_lo_db: f32,
    steady_hi_db: f32,
    hp_prev_x: f32,
    hp_prev_y: f32,
    heard_speech: bool,
    finished: bool,
    decision: Option<VadDecision>,
    min_speech_ms: u64,
    voice_min_dbfs: f32,
    voice_margin_db: f32,
    no_speech_timeout_ms: Option<u64>,
}

impl Default for ClickToTalkVad {
    fn default() -> Self {
        Self::new()
    }
}

impl ClickToTalkVad {
    /// Ignore the first 80 ms after clicking the Mic icon so mouse-up transients
    /// never arm speech onset while the noise floor calibrates.
    pub const ARM_SETTLE_MS: u64 = 80;
    /// Cumulative voice duration required before silence can auto-end the utterance.
    pub const MIN_SPEECH_MS: u64 = 120;
    /// Firmer cumulative voice duration for continuous always-on Local Live capture so
    /// 120-160 ms desk bumps / breaths never trigger spurious ASR turns.
    pub const CONTINUOUS_MIN_SPEECH_MS: u64 = 200;
    /// Continuous quiet time after speech before ending the utterance.
    /// Tuned to 560 ms so natural intra-sentence pauses stay intact while
    /// shaving 240 ms off every utterance and matching early GPU ASR overlap.
    pub const SILENCE_HANGOVER_MS: u64 = 560;
    /// Steady post-speech noise well below peak speech ends the utterance (fan spin-up).
    pub const STEADY_ESCAPE_MS: u64 = 650;
    /// Stop automatically if the user clicked Mic and never spoke.
    pub const NO_SPEECH_TIMEOUT_MS: u64 = 10_000;
    /// Maximum post-onset duration for one utterance before cleanly closing and transcribing
    /// (stays well under the brain's MAX_TALK_S buffer cap so continuous speech never overflows).
    pub const MAX_UTTERANCE_MS: u64 = 30_000;
    /// High-pass cutoff (Hz) removing DC offset and laptop fan/desk rumble before VAD energy.
    const HPF_CUTOFF_HZ: f32 = 100.0;
    /// Absolute voice onset floor (dBFS) and margin above adaptive room noise.
    const VOICE_MIN_DBFS: f32 = -46.0;
    const VOICE_MARGIN_DB: f32 = 10.0;
    /// Continuous Local Live voice onset floor and margin above quiet room floor.
    const CONTINUOUS_VOICE_MIN_DBFS: f32 = -40.0;
    const CONTINUOUS_VOICE_MARGIN_DB: f32 = 14.0;
    /// Hysteresis ceiling (dBFS) for quiet frames after voice onset.
    const QUIET_MIN_DBFS: f32 = -49.0;
    const QUIET_MARGIN_DB: f32 = 6.0;
    /// Steady noise escape bounds (mirrors Python `EnergyVAD`).
    const STEADY_BELOW_PEAK_DB: f32 = 10.0;
    const STEADY_BAND_DB: f32 = 5.0;

    pub fn new() -> Self {
        Self {
            noise_dbfs: -58.0,
            peak_speech_dbfs: -96.0,
            last_dbfs: -96.0,
            chunks: 0,
            elapsed_ms: 0,
            utterance_ms: 0,
            speech_ms: 0,
            pre_onset_gap_ms: 0,
            silence_ms: 0,
            steady_ms: 0,
            steady_lo_db: 0.0,
            steady_hi_db: 0.0,
            hp_prev_x: 0.0,
            hp_prev_y: 0.0,
            heard_speech: false,
            finished: false,
            decision: None,
            min_speech_ms: Self::MIN_SPEECH_MS,
            voice_min_dbfs: Self::VOICE_MIN_DBFS,
            voice_margin_db: Self::VOICE_MARGIN_DB,
            no_speech_timeout_ms: Some(Self::NO_SPEECH_TIMEOUT_MS),
        }
    }

    /// Continuous hands-free detector for Local Live mode:
    /// - Disables `NoSpeechTimeout` so WinMM never closes/reopens mid-word every 10 s.
    /// - Uses a firmer speech onset gate (200 ms, >= -40 dBFS, +14 dB over room floor)
    ///   so brief desk bumps or quiet breaths never fire spurious ASR turns while
    ///   `LocalLivePreRoll` preserves the full 600 ms lead-in before onset.
    pub fn new_continuous() -> Self {
        Self {
            min_speech_ms: Self::CONTINUOUS_MIN_SPEECH_MS,
            voice_min_dbfs: Self::CONTINUOUS_VOICE_MIN_DBFS,
            voice_margin_db: Self::CONTINUOUS_VOICE_MARGIN_DB,
            no_speech_timeout_ms: None,
            ..Self::new()
        }
    }

    /// Snapshot of current VAD metrics for privacy-safe diagnostic logging.
    pub fn snapshot(&self) -> VadSnapshot {
        VadSnapshot {
            chunks: self.chunks,
            elapsed_ms: self.elapsed_ms,
            speech_ms: self.speech_ms,
            silence_ms: self.silence_ms,
            noise_dbfs: self.noise_dbfs,
            peak_speech_dbfs: self.peak_speech_dbfs,
            last_dbfs: self.last_dbfs,
            heard_speech: self.heard_speech,
            decision: self.decision,
        }
    }

    /// Compute 1-pole high-pass filtered RMS dBFS, preserving filter state across chunks.
    fn hp_rms_dbfs(&mut self, pcm16: &[u8], sample_rate: u32) -> f32 {
        let samples = pcm16.len() / 2;
        if samples == 0 || sample_rate == 0 {
            return -96.0;
        }
        let alpha = 1.0_f32 / (1.0 + 2.0 * core::f32::consts::PI * Self::HPF_CUTOFF_HZ / sample_rate as f32);
        let mut prev_x = self.hp_prev_x;
        let mut prev_y = self.hp_prev_y;
        let mut sum_sq = 0.0_f64;
        for pair in pcm16.chunks_exact(2) {
            let x = f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0;
            let y = alpha * (prev_y + x - prev_x);
            prev_x = x;
            prev_y = y;
            let yd = f64::from(y);
            sum_sq += yd * yd;
        }
        self.hp_prev_x = prev_x;
        self.hp_prev_y = if prev_y.abs() < 1e-12 { 0.0 } else { prev_y };
        let rms = (sum_sq / samples as f64).sqrt();
        if rms <= 1e-6 {
            return -96.0;
        }
        (20.0 * rms.log10()) as f32
    }

    fn track_steady_escape(&mut self, db: f32, chunk_ms: u64) -> Option<VadDecision> {
        if db <= self.peak_speech_dbfs - Self::STEADY_BELOW_PEAK_DB {
            if self.steady_ms == 0 {
                self.steady_lo_db = db;
                self.steady_hi_db = db;
                self.steady_ms = chunk_ms;
            } else {
                let lo = self.steady_lo_db.min(db);
                let hi = self.steady_hi_db.max(db);
                if hi - lo <= Self::STEADY_BAND_DB {
                    self.steady_lo_db = lo;
                    self.steady_hi_db = hi;
                    self.steady_ms = self.steady_ms.saturating_add(chunk_ms);
                    if self.steady_ms >= Self::STEADY_ESCAPE_MS {
                        self.finished = true;
                        self.decision = Some(VadDecision::SteadyNoiseEscape);
                        return Some(VadDecision::SteadyNoiseEscape);
                    }
                } else {
                    self.steady_lo_db = db;
                    self.steady_hi_db = db;
                    self.steady_ms = chunk_ms;
                }
            }
        } else {
            self.steady_ms = 0;
        }
        None
    }

    /// Feed one mono 16-bit LE PCM chunk at `sample_rate` Hz.
    pub fn feed_pcm16(&mut self, pcm16: &[u8], sample_rate: u32) -> VadDecision {
        if self.finished || sample_rate == 0 {
            return VadDecision::Continue;
        }
        let samples = pcm16.len() / 2;
        if samples == 0 {
            return VadDecision::Continue;
        }
        let chunk_ms = ((samples as u64).saturating_mul(1_000) / u64::from(sample_rate)).max(1);
        let db = self.hp_rms_dbfs(&pcm16[..samples * 2], sample_rate);
        let first_chunk = self.elapsed_ms == 0;
        self.chunks = self.chunks.saturating_add(1);
        self.last_dbfs = db;
        self.elapsed_ms = self.elapsed_ms.saturating_add(chunk_ms);

        // During the brief initial settle window (80 ms), calibrate room noise floor
        // using the minimum ambient chunk. If the user is already speaking loudly
        // (> -28 dBFS) right as they click Mic, cap the seeded floor at -42 dBFS so
        // immediate speech never poisons the room floor.
        if self.elapsed_ms <= Self::ARM_SETTLE_MS {
            let ceiling = if db > -28.0 { -42.0 } else { -30.0 };
            let clamped = db.clamp(-72.0, ceiling);
            self.noise_dbfs = if first_chunk {
                clamped
            } else {
                self.noise_dbfs.min(clamped)
            };
            return VadDecision::Continue;
        }

        let voice_thresh = self.voice_min_dbfs.max(self.noise_dbfs + self.voice_margin_db);
        let quiet_thresh = Self::QUIET_MIN_DBFS.max(self.noise_dbfs + Self::QUIET_MARGIN_DB);
        let is_voice = db > voice_thresh;
        let is_quiet = db <= quiet_thresh;

        // Track room noise on quiet frames, and before speech onset on moderate ambient noise.
        if is_quiet || (!self.heard_speech && !is_voice) {
            let clamped = db.clamp(-72.0, -30.0);
            self.noise_dbfs = (0.92 * self.noise_dbfs + 0.08 * clamped).clamp(-72.0, -30.0);
        }

        if is_voice {
            self.speech_ms = self.speech_ms.saturating_add(chunk_ms);
            self.pre_onset_gap_ms = 0;
            self.silence_ms = 0;
            if db > self.peak_speech_dbfs {
                self.peak_speech_dbfs = db;
            }
            if self.speech_ms >= self.min_speech_ms {
                self.heard_speech = true;
            }
            if self.heard_speech {
                self.utterance_ms = self.utterance_ms.saturating_add(chunk_ms);
                if self.utterance_ms >= Self::MAX_UTTERANCE_MS {
                    self.finished = true;
                    self.decision = Some(VadDecision::MaxDuration);
                    return VadDecision::MaxDuration;
                }
                if let Some(dec) = self.track_steady_escape(db, chunk_ms) {
                    return dec;
                }
            }
            return VadDecision::Continue;
        }

        if !self.heard_speech {
            // Transient click/bump shorter than `min_speech_ms` resets on quiet or after
            // 120 ms of non-voice hum so scattered knocks never accumulate into false onset
            // and never leave a stale peak_speech_dbfs that prematurely trips steady escape.
            self.pre_onset_gap_ms = self.pre_onset_gap_ms.saturating_add(chunk_ms);
            if is_quiet || self.pre_onset_gap_ms >= 120 {
                self.speech_ms = 0;
                self.peak_speech_dbfs = -96.0;
            }
            if let Some(timeout_ms) = self.no_speech_timeout_ms
                && self.elapsed_ms >= timeout_ms
            {
                self.finished = true;
                self.decision = Some(VadDecision::NoSpeechTimeout);
                return VadDecision::NoSpeechTimeout;
            }
            return VadDecision::Continue;
        }

        self.utterance_ms = self.utterance_ms.saturating_add(chunk_ms);
        if self.utterance_ms >= Self::MAX_UTTERANCE_MS {
            self.finished = true;
            self.decision = Some(VadDecision::MaxDuration);
            return VadDecision::MaxDuration;
        }

        if is_quiet {
            self.steady_ms = 0;
            self.silence_ms = self.silence_ms.saturating_add(chunk_ms);
            if self.silence_ms >= Self::SILENCE_HANGOVER_MS {
                self.finished = true;
                self.decision = Some(VadDecision::EndOfSpeech);
                return VadDecision::EndOfSpeech;
            }
        } else {
            // Soft trailing syllable between quiet and full voice keeps the utterance open,
            // unless it is flat steady fan noise well below peak speech.
            self.silence_ms = 0;
            if let Some(dec) = self.track_steady_escape(db, chunk_ms) {
                return dec;
            }
        }
        VadDecision::Continue
    }
}

/// Bounded in-RAM mixer for optional Windows system-audio sharing (`--system-audio`
/// / Live "Share system audio"). Receives 24 kHz mono resampled WASAPI loopback
/// samples and mixes them smoothly under the user's microphone stream with soft
/// headroom limiting so speech remains intelligible and never hard-clips.
#[derive(Debug, Clone)]
pub struct SystemAudioMixer {
    buf: VecDeque<f32>,
    max_samples: usize,
}

impl Default for SystemAudioMixer {
    fn default() -> Self {
        Self::new(SAMPLE_RATE as usize)
    }
}

impl SystemAudioMixer {
    /// Default mix gain keeping microphone speech prominent over desktop media.
    pub const DEFAULT_GAIN: f32 = 0.55;

    pub fn new(max_samples: usize) -> Self {
        let cap = max_samples.max(960);
        Self {
            buf: VecDeque::with_capacity(cap.min(SAMPLE_RATE as usize)),
            max_samples: cap,
        }
    }

    pub fn push_system_f32(&mut self, samples: &[f32]) {
        for &s in samples {
            if self.buf.len() >= self.max_samples {
                self.buf.pop_front();
            }
            self.buf.push_back(if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
    }

    pub fn buffered_samples(&self) -> usize {
        self.buf.len()
    }

    /// Mix available system playback audio into `mic_pcm16` (24 kHz mono PCM16LE).
    /// When no system audio is buffered, returns `mic_pcm16` unchanged.
    pub fn mix_into_pcm16(&mut self, mic_pcm16: &[u8], gain: f32) -> Vec<u8> {
        let n = mic_pcm16.len() / 2;
        if n == 0 || self.buf.is_empty() {
            return mic_pcm16.to_vec();
        }
        let g = if gain.is_finite() {
            gain.clamp(0.0, 0.85)
        } else {
            Self::DEFAULT_GAIN
        };
        // Keep system audio tightly aligned to real-time mic capture (drop stale backlog > 3 chunks).
        let max_lag = n.saturating_mul(3);
        if self.buf.len() > max_lag {
            let drop_n = self.buf.len() - max_lag;
            self.buf.drain(..drop_n);
        }
        let mut out = Vec::with_capacity(n * 2);
        for pair in mic_pcm16.chunks_exact(2) {
            let mic = f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0;
            let sys = self.buf.pop_front().unwrap_or(0.0);
            // Smooth soft-clipper preserves mic clarity under loud desktop audio.
            let combined = (mic + sys * g).tanh();
            let q = (combined * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            out.extend_from_slice(&q.to_le_bytes());
        }
        out
    }
}

/// Debounced tracker for Windows audio endpoint hot-plug / default-device switches
/// (e.g., plugging/unplugging Bluetooth headphones or USB mics).
#[derive(Debug, Clone, Default)]
pub struct AudioHotplugTracker {
    last_capture_id: Option<String>,
    last_render_id: Option<String>,
    pending_since_ms: Option<u64>,
    rebinds: u64,
}

impl AudioHotplugTracker {
    pub const DEFAULT_DEBOUNCE_MS: u64 = 350;

    pub fn new() -> Self {
        Self::default()
    }

    /// Record the latest default capture/render endpoint IDs. Returns true if an endpoint changed.
    pub fn observe(&mut self, capture_id: Option<String>, render_id: Option<String>, now_ms: u64) -> bool {
        if self.last_capture_id.is_none() && self.last_render_id.is_none() {
            self.last_capture_id = capture_id;
            self.last_render_id = render_id;
            return false;
        }
        let changed = self.last_capture_id != capture_id || self.last_render_id != render_id;
        if changed {
            self.last_capture_id = capture_id;
            self.last_render_id = render_id;
            self.pending_since_ms = Some(now_ms);
        }
        changed
    }

    /// True once a detected device change has settled for `debounce_ms`.
    pub fn poll_rebind_ready(&mut self, now_ms: u64, debounce_ms: u64) -> bool {
        let Some(since) = self.pending_since_ms else {
            return false;
        };
        if now_ms.saturating_sub(since) >= debounce_ms {
            self.pending_since_ms = None;
            self.rebinds = self.rebinds.saturating_add(1);
            true
        } else {
            false
        }
    }

    pub fn rebind_count(&self) -> u64 {
        self.rebinds
    }
}

/// Outcome of checking a local-ASR transcript against offline wake/stop phrases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeMatch {
    /// Wake phrase matched; `remainder` carries any command spoken in the same breath.
    Wake { remainder: Option<String> },
    /// Hands-free stop phrase matched (supplements hardware `Esc` twice, never replaces it).
    Stop,
    /// Ambient speech unrelated to wake/stop — ignore silently in standby.
    None,
}

/// Offline wake/stop phrase matcher designed for zero-cloud standby voice gating.
/// Matches normalized Chinese and English phrases plus bounded edit-distance
/// tolerance for common ASR phonetic variants ("free fall", "freefour", etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeWordMatcher {
    pub wake_phrases: Vec<String>,
    pub stop_phrases: Vec<String>,
}

impl Default for WakeWordMatcher {
    fn default() -> Self {
        Self {
            wake_phrases: vec![
                "你好freefall".into(),
                "你好小飞".into(),
                "小飞同学".into(),
                "hey freefall".into(),
                "ok freefall".into(),
                "hi freefall".into(),
            ],
            stop_phrases: vec![
                "停止freefall".into(),
                "停下freefall".into(),
                "stop freefall".into(),
                "停止小飞".into(),
                "全部停止".into(),
            ],
        }
    }
}

fn normalize_wake_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    // Common ASR phonetic splits / homophones for "freefall".
    out.replace("freefour", "freefall")
        .replace("freefor", "freefall")
        .replace("freephone", "freefall")
        .replace("飞佛", "freefall")
}

fn bounded_ascii_edit_le1(a: &str, b: &str) -> bool {
    if !a.is_ascii() || !b.is_ascii() {
        return a == b;
    }
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len().abs_diff(bb.len()) > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0usize, 0usize, 0usize);
    while i < ab.len() && j < bb.len() {
        if ab[i] == bb[j] {
            i += 1;
            j += 1;
        } else {
            edits += 1;
            if edits > 1 {
                return false;
            }
            if ab.len() > bb.len() {
                i += 1;
            } else if bb.len() > ab.len() {
                j += 1;
            } else {
                i += 1;
                j += 1;
            }
        }
    }
    edits + (ab.len() - i) + (bb.len() - j) <= 1
}

/// Strip the leading normalized `needle` prefix from `raw`, returning the clean
/// remaining command text (preserving original casing and punctuation).
fn strip_normalized_prefix(raw: &str, norm_needle: &str) -> Option<String> {
    let target_chars = norm_needle.chars().count();
    if target_chars == 0 {
        return None;
    }
    let mut seen_norm = String::new();
    for (idx, c) in raw.char_indices() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                seen_norm.push(lc);
            }
        }
        let canon = seen_norm
            .replace("freefour", "freefall")
            .replace("freefor", "freefall")
            .replace("freephone", "freefall")
            .replace("飞佛", "freefall");
        let cut_byte = idx + c.len_utf8();
        if canon == norm_needle || (canon.len() >= 7 && bounded_ascii_edit_le1(&canon, norm_needle)) {
            let rest = raw[cut_byte..]
                .trim_start_matches(|ch: char| {
                    ch.is_whitespace() || matches!(ch, ',' | '，' | '。' | '.' | ':' | '：' | '!' | '！' | '、')
                })
                .trim();
            return Some(rest.to_string());
        }
        if canon.chars().count() > target_chars + 2 {
            break;
        }
    }
    None
}

impl WakeWordMatcher {
    /// Build a matcher merging optional user custom wake phrase (comma-separated) with defaults.
    pub fn with_custom_phrase(custom: &str) -> Self {
        let mut m = Self::default();
        for part in custom.split([',', '，', ';', '；']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                m.wake_phrases.insert(0, trimmed.to_string());
            }
        }
        m
    }

    pub fn classify(&self, transcript: &str) -> WakeMatch {
        let norm = normalize_wake_text(transcript);
        if norm.is_empty() {
            return WakeMatch::None;
        }
        // Check stop phrases first so "stop freefall" never accidentally wakes.
        for stop in &self.stop_phrases {
            let n = normalize_wake_text(stop);
            if !n.is_empty() && (norm.contains(&n) || (n.len() >= 8 && bounded_ascii_edit_le1(&norm, &n))) {
                return WakeMatch::Stop;
            }
        }
        for wake in &self.wake_phrases {
            let n = normalize_wake_text(wake);
            if n.is_empty() {
                continue;
            }
            if let Some(rest) = strip_normalized_prefix(transcript, &n) {
                return WakeMatch::Wake {
                    remainder: (!rest.is_empty()).then_some(rest),
                };
            }
            if norm == n || (n.len() >= 8 && bounded_ascii_edit_le1(&norm, &n)) {
                return WakeMatch::Wake { remainder: None };
            }
        }
        WakeMatch::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_reference(len: usize) -> Vec<f32> {
        // Pseudo-broadband multi-tone + LCG speech-like excitation for fast NLMS convergence.
        let mut state: u32 = 0x1234_5678;
        (0..len)
            .map(|i| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((state >> 16) as f32 / 32768.0 - 1.0) * 0.25;
                let tone = (i as f32 * 0.09).sin() * 0.12 + (i as f32 * 0.21).cos() * 0.08;
                (noise + tone).clamp(-0.9, 0.9)
            })
            .collect()
    }

    #[test]
    fn cancels_delayed_speaker_echo_by_over_10_db() {
        let mut aec = AecFilter::new(128);
        let chunk_samples = 960;
        let delay = 24usize;
        let total = chunk_samples * 10;
        let reference = synthetic_reference(total);
        // Simulate acoustic path: 24-sample delay, 0.6x gain + 40-sample reflection 0.2x.
        let mut mic = vec![0.0f32; total];
        for i in 0..total {
            let mut y = 0.0f32;
            if i >= delay {
                y += 0.6 * reference[i - delay];
            }
            if i >= delay + 16 {
                y += 0.2 * reference[i - delay - 16];
            }
            mic[i] = y.clamp(-1.0, 1.0);
        }

        let mut last_in_rms = 0.0f32;
        let mut last_out_rms = 0.0f32;
        for c in 0..10 {
            let r_slice = &reference[c * chunk_samples..(c + 1) * chunk_samples];
            let m_slice = &mic[c * chunk_samples..(c + 1) * chunk_samples];
            aec.push_reference_f32(r_slice);
            let mic_bytes = f32_to_pcm16(m_slice);
            let (out_bytes, barge) = aec.process_chunk(&mic_bytes);
            assert!(!barge, "pure speaker echo must not trigger barge-in");
            if c == 9 {
                last_in_rms = slice_rms(m_slice);
                last_out_rms = slice_rms(&pcm16_to_f32(&out_bytes));
            }
        }
        let reduction_db = 20.0 * (last_in_rms / last_out_rms.max(1e-6)).log10();
        assert!(
            reduction_db >= 12.0,
            "expected >= 12 dB echo reduction, got {reduction_db:.1} dB (in={last_in_rms:.4}, out={last_out_rms:.4})"
        );
    }

    #[test]
    fn transparent_when_speakers_are_silent() {
        let mut aec = AecFilter::default();
        let speech: Vec<f32> = (0..960).map(|i| (i as f32 * 0.12).sin() * 0.35).collect();
        let bytes = f32_to_pcm16(&speech);
        let (out, barge) = aec.process_chunk(&bytes);
        assert_eq!(out, bytes);
        assert!(!barge);
    }

    #[test]
    fn detects_sustained_near_end_barge_in_over_playback() {
        let mut aec = AecFilter::new(128);
        let chunk_samples = 960;
        let reference = synthetic_reference(chunk_samples * 5);
        let mut triggered = false;
        for c in 0..5 {
            let r_slice = &reference[c * chunk_samples..(c + 1) * chunk_samples];
            aec.push_reference_f32(r_slice);
            let mic: Vec<f32> = r_slice
                .iter()
                .enumerate()
                .map(|(i, &r)| {
                    // Add strong near-end voice on chunks 2..4.
                    let voice = if c >= 2 { (i as f32 * 0.14).sin() * 0.55 } else { 0.0 };
                    (r * 0.3 + voice).clamp(-1.0, 1.0)
                })
                .collect();
            let (_, barge) = aec.process_chunk(&f32_to_pcm16(&mic));
            if c < 2 {
                assert!(!barge);
            }
            if barge {
                triggered = true;
            }
        }
        assert!(triggered, "expected sustained near-end speech to trigger barge-in");
    }

    #[test]
    fn handles_odd_bytes_empty_and_non_finite_inputs_safely() {
        let mut aec = AecFilter::default();
        aec.push_reference_f32(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.2]);
        let (empty, barge) = aec.process_chunk(&[]);
        assert!(empty.is_empty() && !barge);
        let (one, barge) = aec.process_chunk(&[0x42]);
        assert!(one.is_empty() && !barge);
        let (trimmed, _) = aec.process_chunk(&[0x00, 0x10, 0xFF]);
        assert_eq!(trimmed.len(), 2);
    }

    #[test]
    fn resamples_48k_stereo_to_24k_mono_and_detects_loopback_devices() {
        let mut stereo_48k = Vec::with_capacity(960 * 2);
        for i in 0..960 {
            let v = (i as f32 * 0.05).sin() * 0.5;
            stereo_48k.push(v);
            stereo_48k.push(v);
        }
        let mono_24k = resample_to_24k_mono(&stereo_48k, 48_000, 2);
        assert_eq!(mono_24k.len(), 480);
        assert!((mono_24k[10] - (20.0f32 * 0.05).sin() * 0.5).abs() < 0.02);

        assert!(is_loopback_mic_name("Stereo Mix (Realtek(R) Audio)"));
        assert!(is_loopback_mic_name("立体声混音 (Realtek High Definition Audio)"));
        assert!(is_loopback_mic_name("CABLE Output (VB-Audio Virtual Cable)"));
        assert!(!is_loopback_mic_name("Microphone Array (Intel Smart Sound)"));

        // Malformed ultra-low driver sample rate is capped rather than exhausting memory.
        let capped = resample_to_24k_mono(&[0.1f32; 100], 1, 1);
        assert!(capped.len() <= SAMPLE_RATE as usize * 10);
    }

    #[test]
    fn barge_in_resets_streak_after_firing() {
        let mut aec = AecFilter::new(64);
        let chunk_samples = 960;
        let reference = synthetic_reference(chunk_samples * 4);
        let mut triggers = Vec::new();
        for c in 0..4 {
            let r_slice = &reference[c * chunk_samples..(c + 1) * chunk_samples];
            aec.push_reference_f32(r_slice);
            let mic: Vec<f32> = r_slice
                .iter()
                .enumerate()
                .map(|(i, &r)| (r * 0.25 + (i as f32 * 0.14).sin() * 0.6).clamp(-1.0, 1.0))
                .collect();
            let (_, barge) = aec.process_chunk(&f32_to_pcm16(&mic));
            triggers.push(barge);
        }
        // Fires on chunks 1 and 3 (every BARGE_IN_CHUNKS=2 chunks), not on consecutive chunks 1,2,3.
        assert_eq!(triggers, vec![false, true, false, true]);
    }

    fn tone_chunk_pcm16(amp: f32, ms: u32) -> Vec<u8> {
        let n = (SAMPLE_RATE as usize * ms as usize) / 1_000;
        let samples: Vec<f32> = (0..n).map(|i| (i as f32 * 0.14).sin() * amp).collect();
        f32_to_pcm16(&samples)
    }

    #[test]
    fn click_to_talk_vad_stops_after_speech_and_silence_hangover() {
        let mut vad = ClickToTalkVad::new();
        let quiet = tone_chunk_pcm16(0.0005, 40);
        let speech = tone_chunk_pcm16(0.18, 40);

        // Initial settle + mouse click impulse must NOT trigger speech onset.
        assert_eq!(vad.feed_pcm16(&speech, SAMPLE_RATE), VadDecision::Continue);
        for _ in 0..4 {
            assert_eq!(vad.feed_pcm16(&quiet, SAMPLE_RATE), VadDecision::Continue);
        }

        // Real speech (400 ms), short mid-sentence breath pause (480 ms), then more speech (240 ms).
        for _ in 0..10 {
            assert_eq!(vad.feed_pcm16(&speech, SAMPLE_RATE), VadDecision::Continue);
        }
        for _ in 0..12 {
            assert_eq!(vad.feed_pcm16(&quiet, SAMPLE_RATE), VadDecision::Continue);
        }
        for _ in 0..6 {
            assert_eq!(vad.feed_pcm16(&speech, SAMPLE_RATE), VadDecision::Continue);
        }

        // Trailing silence reaches SILENCE_HANGOVER_MS (560 ms, plus <= 1 chunk for 1-pole HPF ring-down).
        let mut ended_at = None;
        for idx in 1..=30 {
            if vad.feed_pcm16(&quiet, SAMPLE_RATE) == VadDecision::EndOfSpeech {
                ended_at = Some(idx * 40);
                break;
            }
        }
        assert!(
            matches!(ended_at, Some(560..=640)),
            "expected EndOfSpeech in 560..=640 ms, got {ended_at:?}"
        );
        // Latches finished so duplicate stop signals are never emitted.
        assert_eq!(vad.feed_pcm16(&quiet, SAMPLE_RATE), VadDecision::Continue);
    }

    #[test]
    fn click_to_talk_vad_ignores_brief_clicks_and_times_out_on_silence() {
        let mut vad = ClickToTalkVad::new();
        let quiet = tone_chunk_pcm16(0.0005, 40);
        let click = tone_chunk_pcm16(0.25, 40);

        // Settle period.
        for _ in 0..5 {
            assert_eq!(vad.feed_pcm16(&quiet, SAMPLE_RATE), VadDecision::Continue);
        }
        // One isolated 40 ms click (< MIN_SPEECH_MS) followed by quiet must NOT count as speech.
        assert_eq!(vad.feed_pcm16(&click, SAMPLE_RATE), VadDecision::Continue);
        for _ in 0..40 {
            assert_eq!(vad.feed_pcm16(&quiet, SAMPLE_RATE), VadDecision::Continue);
        }

        // Prolonged silence eventually hits NO_SPEECH_TIMEOUT_MS.
        let mut timed_out = false;
        for _ in 0..240 {
            if vad.feed_pcm16(&quiet, SAMPLE_RATE) == VadDecision::NoSpeechTimeout {
                timed_out = true;
                break;
            }
        }
        assert!(timed_out, "expected no-speech timeout on prolonged silence");
    }

    #[test]
    fn click_to_talk_vad_adapts_to_steady_fan_noise() {
        let mut vad = ClickToTalkVad::new();
        // Steady laptop fan hum (~ -36 dBFS, amp ~ 0.022).
        let fan = tone_chunk_pcm16(0.022, 40);
        let voice = tone_chunk_pcm16(0.25, 40);

        // 2 seconds of pure fan noise must NOT falsely trigger speech onset.
        for _ in 0..50 {
            assert_eq!(vad.feed_pcm16(&fan, SAMPLE_RATE), VadDecision::Continue);
        }
        // Clear speech over fan noise followed by return to fan noise triggers EndOfSpeech.
        for _ in 0..8 {
            assert_eq!(vad.feed_pcm16(&voice, SAMPLE_RATE), VadDecision::Continue);
        }
        let mut ended = false;
        for _ in 0..35 {
            if vad.feed_pcm16(&fan, SAMPLE_RATE) == VadDecision::EndOfSpeech {
                ended = true;
                break;
            }
        }
        assert!(ended, "expected EndOfSpeech when returning to steady fan noise");
    }

    #[test]
    fn headphones_playback_uncorrelated_with_mic_never_attenuates_near_end_voice() {
        // Simulates background music (e.g. SodaMusic on headphones at ref_rms ~= 0.25)
        // while the user speaks moderately into the mic (mic_rms ~= 0.05) with zero
        // acoustic echo coupling between playback and mic. ERLE-gated suppression
        // MUST preserve near-end speech instead of crushing it by 0.15x.
        let mut aec = AecFilter::new(128);
        let chunk_samples = 960;
        let reference = synthetic_reference(chunk_samples * 6);
        let mut total_in_rms = 0.0f32;
        let mut total_out_rms = 0.0f32;
        for c in 0..6 {
            let r_slice: Vec<f32> = reference[c * chunk_samples..(c + 1) * chunk_samples]
                .iter()
                .map(|&v| (v * 1.6).clamp(-0.95, 0.95))
                .collect();
            aec.push_reference_f32(&r_slice);
            // Uncorrelated pure near-end human voice at ~ -26 dBFS.
            let voice: Vec<f32> = (0..chunk_samples)
                .map(|i| ((c * chunk_samples + i) as f32 * 0.075).sin() * 0.07)
                .collect();
            let (out_bytes, _) = aec.process_chunk(&f32_to_pcm16(&voice));
            let out_f32 = pcm16_to_f32(&out_bytes);
            if c >= 2 {
                total_in_rms += slice_rms(&voice);
                total_out_rms += slice_rms(&out_f32);
            }
        }
        let ratio = total_out_rms / total_in_rms.max(1e-6);
        assert!(
            ratio >= 0.85,
            "uncorrelated headphone playback must not crush near-end voice (preserved ratio={ratio:.2})"
        );
        assert_eq!(aec.stats().attenuated_chunks, 0);
    }

    #[test]
    fn click_to_talk_vad_handles_immediate_speech_low_rumble_and_fan_ramp_up() {
        // 1. Speaking immediately on chunk 0 right as Mic is clicked must NOT poison noise floor.
        let mut vad = ClickToTalkVad::new();
        let voice = tone_chunk_pcm16(0.28, 40);
        let quiet = tone_chunk_pcm16(0.0005, 40);
        for _ in 0..8 {
            assert_eq!(vad.feed_pcm16(&voice, SAMPLE_RATE), VadDecision::Continue);
        }
        assert!(vad.snapshot().heard_speech, "immediate speech must register");
        let mut ended = false;
        for _ in 0..25 {
            if vad.feed_pcm16(&quiet, SAMPLE_RATE) == VadDecision::EndOfSpeech {
                ended = true;
                break;
            }
        }
        assert!(ended);

        // 2. Heavy DC bias + 30 Hz desk/fan rumble must be stripped by 100 Hz HPF.
        let mut vad_rumble = ClickToTalkVad::new();
        let rumble_samples: Vec<f32> = (0..960)
            .map(|i| 0.12 + 0.04 * (2.0 * core::f32::consts::PI * 30.0 * i as f32 / SAMPLE_RATE as f32).sin())
            .collect();
        let rumble = f32_to_pcm16(&rumble_samples);
        for _ in 0..20 {
            assert_eq!(vad_rumble.feed_pcm16(&rumble, SAMPLE_RATE), VadDecision::Continue);
        }
        assert!(
            !vad_rumble.snapshot().heard_speech,
            "DC bias + 30 Hz rumble must not trigger speech onset"
        );

        // 3. Laptop fan ramps up mid-utterance above initial quiet floor -> SteadyNoiseEscape ends cleanly.
        let mut vad_escape = ClickToTalkVad::new();
        for _ in 0..3 {
            assert_eq!(vad_escape.feed_pcm16(&quiet, SAMPLE_RATE), VadDecision::Continue);
        }
        for _ in 0..8 {
            assert_eq!(vad_escape.feed_pcm16(&voice, SAMPLE_RATE), VadDecision::Continue);
        }
        // Sudden fan noise at ~ -33 dBFS (above quiet_thresh -47, but > 10 dB below peak voice ~ -14 dBFS).
        let louder_fan = tone_chunk_pcm16(0.032, 40);
        let mut escaped = false;
        for _ in 0..30 {
            if vad_escape.feed_pcm16(&louder_fan, SAMPLE_RATE) == VadDecision::SteadyNoiseEscape {
                escaped = true;
                break;
            }
        }
        assert!(escaped, "steady post-speech fan spin-up must trigger SteadyNoiseEscape");

        // 4. Privacy-safe diagnostic formatting never requires or emits speech text.
        let line = format_voice_diag_line(
            1_700_000_000,
            "click",
            "steady_noise_escape",
            true,
            41,
            Some(vad_escape.snapshot()),
        );
        assert!(line.contains("mode=click") && line.contains("stop=steady_noise_escape") && line.contains("chunks=41"));
    }

    #[test]
    fn local_live_pre_roll_withholds_silence_and_flushes_chronologically_on_onset() {
        let mut gate = LocalLivePreRoll::new();
        assert!(!gate.is_streaming());
        // 20 quiet chunks: zero bytes forwarded, only the latest PRE_ROLL_CHUNKS (15) kept.
        for i in 0u8..20 {
            let out = gate.push(vec![i; 4], false);
            assert!(out.is_empty());
            assert!(!gate.is_streaming());
        }
        // Speech onset on chunk 20: flushes chunks 5..20 (15 pre-roll) + chunk 20 = 16 chunks in order.
        let flushed = gate.push(vec![20; 4], true);
        assert!(gate.is_streaming());
        assert_eq!(flushed.len(), LocalLivePreRoll::PRE_ROLL_CHUNKS + 1);
        let ids: Vec<u8> = flushed.iter().map(|c| c[0]).collect();
        let expected_start = 20u8 - LocalLivePreRoll::PRE_ROLL_CHUNKS as u8;
        assert_eq!(ids, (expected_start..=20).collect::<Vec<_>>());
        // Subsequent chunks stream straight through (even after speech stops during hangover).
        let tail = gate.push(vec![21; 4], false);
        assert_eq!(tail, vec![vec![21; 4]]);
    }

    #[test]
    fn continuous_vad_never_times_out_on_long_silence_and_rejects_faint_micro_noise() {
        let mut vad = ClickToTalkVad::new_continuous();
        let quiet = vec![0u8; 960 * 2]; // 40 ms @ 24 kHz
        // 15 seconds of silence: never drops the mic via NoSpeechTimeout.
        for _ in 0..375 {
            assert_eq!(vad.feed_pcm16(&quiet, 24_000), VadDecision::Continue);
        }
        assert!(!vad.snapshot().heard_speech);

        // Faint 160 ms ambient bump around -42 dBFS (~0.011 peak sine -> -42.2 dBFS RMS) must NOT arm.
        let faint: Vec<u8> = (0..960)
            .flat_map(|i| {
                let s = (0.011 * (2.0 * core::f32::consts::PI * 350.0 * i as f32 / 24_000.0).sin() * 32767.0) as i16;
                s.to_le_bytes()
            })
            .collect();
        for _ in 0..4 {
            assert_eq!(vad.feed_pcm16(&faint, 24_000), VadDecision::Continue);
        }
        assert!(!vad.snapshot().heard_speech);
        // Brief loud click (160 ms, under 200 ms CONTINUOUS_MIN_SPEECH_MS) also resets on quiet.
        let loud: Vec<u8> = (0..960)
            .flat_map(|i| {
                let s = (0.12 * (2.0 * core::f32::consts::PI * 440.0 * i as f32 / 24_000.0).sin() * 32767.0) as i16;
                s.to_le_bytes()
            })
            .collect();
        for _ in 0..4 {
            assert_eq!(vad.feed_pcm16(&loud, 24_000), VadDecision::Continue);
        }
        assert!(!vad.snapshot().heard_speech);
        assert_eq!(vad.feed_pcm16(&quiet, 24_000), VadDecision::Continue);

        // Real human utterance (400 ms @ ~-21 dBFS) arms onset and auto-stops after 560 ms quiet.
        for _ in 0..10 {
            assert_eq!(vad.feed_pcm16(&loud, 24_000), VadDecision::Continue);
        }
        assert!(vad.snapshot().heard_speech);
        let mut stopped = VadDecision::Continue;
        for _ in 0..25 {
            stopped = vad.feed_pcm16(&quiet, 24_000);
            if stopped != VadDecision::Continue {
                break;
            }
        }
        assert_eq!(stopped, VadDecision::EndOfSpeech);
    }

    #[test]
    fn continuous_vad_resets_pre_onset_peak_and_gap_across_scattered_knocks() {
        let mut vad = ClickToTalkVad::new_continuous();
        let quiet = vec![0u8; 960 * 2]; // 40 ms @ 24 kHz
        for _ in 0..4 {
            assert_eq!(vad.feed_pcm16(&quiet, 24_000), VadDecision::Continue);
        }
        // Very loud 80 ms desk knock (-4 dBFS), followed by 160 ms moderate hum (-44 dBFS, between
        // quiet_thresh and voice_thresh), followed by another 80 ms knock: must NEVER accumulate
        // to onset and must reset peak_speech_dbfs back to -96.0.
        let knock: Vec<u8> = (0..960)
            .flat_map(|i| {
                let s = (0.85 * (2.0 * core::f32::consts::PI * 500.0 * i as f32 / 24_000.0).sin() * 32767.0) as i16;
                s.to_le_bytes()
            })
            .collect();
        let hum: Vec<u8> = (0..960)
            .flat_map(|i| {
                let s = (0.009 * (2.0 * core::f32::consts::PI * 280.0 * i as f32 / 24_000.0).sin() * 32767.0) as i16;
                s.to_le_bytes()
            })
            .collect();
        for _ in 0..2 {
            assert_eq!(vad.feed_pcm16(&knock, 24_000), VadDecision::Continue);
        }
        for _ in 0..4 {
            assert_eq!(vad.feed_pcm16(&hum, 24_000), VadDecision::Continue);
        }
        assert!(!vad.snapshot().heard_speech);
        assert!(vad.snapshot().peak_speech_dbfs < -90.0);

        // Now user speaks steadily at -24 dBFS for 1.2 s: must NOT trip SteadyNoiseEscape from the
        // earlier -4 dBFS knock!
        let speech: Vec<u8> = (0..960)
            .flat_map(|i| {
                let s = (0.09 * (2.0 * core::f32::consts::PI * 440.0 * i as f32 / 24_000.0).sin() * 32767.0) as i16;
                s.to_le_bytes()
            })
            .collect();
        for _ in 0..30 {
            assert_eq!(vad.feed_pcm16(&speech, 24_000), VadDecision::Continue);
        }
        assert!(vad.snapshot().heard_speech);
        assert!(vad.snapshot().peak_speech_dbfs < -18.0);
    }

    #[test]
    fn vad_caps_continuous_utterance_at_max_duration_without_capping_continuous_silence() {
        // 35 seconds of silence in continuous Local Live must never trigger MaxDuration.
        let mut continuous = ClickToTalkVad::new_continuous();
        let quiet = vec![0u8; 960 * 2]; // 40 ms @ 24 kHz
        for _ in 0..875 {
            assert_eq!(continuous.feed_pcm16(&quiet, 24_000), VadDecision::Continue);
        }
        assert!(!continuous.snapshot().heard_speech);

        // Continuous post-onset speech in Click-to-Talk (or Local Live) must cap at MAX_UTTERANCE_MS
        // and emit MaxDuration so the utterance transcribes cleanly instead of overflowing MAX_TALK_S.
        let mut vad = ClickToTalkVad::new();
        for _ in 0..3 {
            assert_eq!(vad.feed_pcm16(&quiet, 24_000), VadDecision::Continue);
        }
        let speech: Vec<u8> = (0..960)
            .flat_map(|i| {
                let s = (0.14 * (2.0 * core::f32::consts::PI * 440.0 * i as f32 / 24_000.0).sin() * 32767.0) as i16;
                s.to_le_bytes()
            })
            .collect();
        let mut decision = VadDecision::Continue;
        let mut chunks_fed = 0u32;
        for _ in 0..900 {
            chunks_fed += 1;
            decision = vad.feed_pcm16(&speech, 24_000);
            if decision != VadDecision::Continue {
                break;
            }
        }
        assert_eq!(decision, VadDecision::MaxDuration);
        assert_eq!(decision.as_str(), "max_duration");
        // Must fire near MAX_UTTERANCE_MS (30 s = 750 chunks of 40 ms) plus onset chunks, well under 36 s.
        assert!(
            (750..=765).contains(&chunks_fed),
            "unexpected chunk count: {chunks_fed}"
        );
    }

    #[test]
    fn system_audio_mixer_blends_cleanly_and_bounds_backlog() {
        let mut mixer = SystemAudioMixer::default();
        let mic_samples: Vec<f32> = (0..960).map(|i| 0.35 * (i as f32 * 0.1).sin()).collect();
        let mic_pcm = f32_to_pcm16(&mic_samples);
        // Empty mixer returns exact mic bytes.
        assert_eq!(mixer.mix_into_pcm16(&mic_pcm, SystemAudioMixer::DEFAULT_GAIN), mic_pcm);

        // Push 6 chunks of loud system audio -> mixer trims stale lag and soft-clips without overflow.
        let sys_loud = vec![0.95f32; 960 * 6];
        mixer.push_system_f32(&sys_loud);
        let mixed = mixer.mix_into_pcm16(&mic_pcm, SystemAudioMixer::DEFAULT_GAIN);
        assert_eq!(mixed.len(), mic_pcm.len());
        let mixed_f32 = pcm16_to_f32(&mixed);
        assert!(mixed_f32.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        // Mixed energy differs from raw mic and stays bounded.
        assert_ne!(mixed, mic_pcm);
        assert!(mixer.buffered_samples() <= 960 * 2);
    }

    #[test]
    fn audio_hotplug_tracker_debounces_burst_device_switches() {
        let mut tr = AudioHotplugTracker::new();
        assert!(!tr.observe(Some("mic-1".into()), Some("spk-1".into()), 100));
        assert!(!tr.poll_rebind_ready(500, AudioHotplugTracker::DEFAULT_DEBOUNCE_MS));
        // Rapid Bluetooth HFP switch fires two changes within 120 ms -> collapsed to one rebind.
        assert!(tr.observe(Some("bt-mic".into()), Some("spk-1".into()), 1_000));
        assert!(!tr.poll_rebind_ready(1_100, AudioHotplugTracker::DEFAULT_DEBOUNCE_MS));
        assert!(tr.observe(Some("bt-mic".into()), Some("bt-spk".into()), 1_120));
        assert!(!tr.poll_rebind_ready(1_400, AudioHotplugTracker::DEFAULT_DEBOUNCE_MS));
        assert!(tr.poll_rebind_ready(1_470, AudioHotplugTracker::DEFAULT_DEBOUNCE_MS));
        assert_eq!(tr.rebind_count(), 1);
        assert!(!tr.poll_rebind_ready(2_000, AudioHotplugTracker::DEFAULT_DEBOUNCE_MS));
    }

    #[test]
    fn wake_word_matcher_handles_cn_en_homophones_and_stop_priority() {
        let m = WakeWordMatcher::default();
        assert_eq!(
            m.classify("你好 Freefall，帮我打开记事本"),
            WakeMatch::Wake {
                remainder: Some("帮我打开记事本".into())
            }
        );
        assert_eq!(
            m.classify("Hey freefour! Open Chrome"),
            WakeMatch::Wake {
                remainder: Some("Open Chrome".into())
            }
        );
        assert_eq!(m.classify("你好小飞"), WakeMatch::Wake { remainder: None });
        assert_eq!(m.classify("停止 Freefall"), WakeMatch::Stop);
        assert_eq!(m.classify("stop freefall please"), WakeMatch::Stop);
        assert_eq!(m.classify("今天天气不错"), WakeMatch::None);

        let custom = WakeWordMatcher::with_custom_phrase("嗨助手");
        assert_eq!(
            custom.classify("嗨助手，保存文件"),
            WakeMatch::Wake {
                remainder: Some("保存文件".into())
            }
        );
    }
}
