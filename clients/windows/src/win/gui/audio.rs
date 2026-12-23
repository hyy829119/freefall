//! Windows audio I/O for Freefall: 24 kHz mono 16-bit LE PCM microphone
//! capture (40 ms chunks + RMS level), optional WASAPI Loopback reference +
//! NLMS Acoustic Echo Cancellation / voice barge-in, and streaming 24 kHz mono
//! 16-bit LE playback (`VoicePlayer`) using WinMM (`CALLBACK_EVENT`, never
//! calling WinMM from a callback thread).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, CALLBACK_EVENT, HWAVEIN, HWAVEOUT, IAudioCaptureClient,
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR,
    WAVEINCAPSW, WHDR_DONE, eCapture, eConsole, eRender, waveInAddBuffer, waveInClose, waveInGetDevCapsW,
    waveInGetNumDevs, waveInOpen, waveInPrepareHeader, waveInReset, waveInStart, waveInStop, waveInUnprepareHeader,
    waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader, waveOutWrite,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use crate::ui::aec::{AecFilter, SystemAudioMixer, resample_to_24k_mono};

pub const SAMPLE_RATE: u32 = 24_000;
/// 40 ms of 24 kHz mono 16-bit PCM = 960 samples = 1,920 bytes.
pub const CHUNK_BYTES: usize = 1_920;
const RING_BUFFERS: usize = 8;

fn pcm_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// List available microphone device names on Windows.
pub fn list_microphones() -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: WinMM query on integer indices 0..count.
    unsafe {
        let count = waveInGetNumDevs();
        for i in 0..count {
            let mut caps = WAVEINCAPSW::default();
            if waveInGetDevCapsW(i as usize, &mut caps, size_of::<WAVEINCAPSW>() as u32) == 0 {
                let pname = caps.szPname;
                let end = pname.iter().position(|&c| c == 0).unwrap_or(pname.len());
                let name = String::from_utf16_lossy(&pname[..end]).trim().to_string();
                if !name.is_empty() {
                    out.push(name);
                }
            }
        }
    }
    out
}

fn device_id_for(preferred: &str) -> u32 {
    let want = preferred.trim();
    if want.is_empty() {
        return WAVE_MAPPER;
    }
    // SAFETY: WinMM query on integer indices 0..count so returned index matches WinMM device ID.
    unsafe {
        let count = waveInGetNumDevs();
        for i in 0..count {
            let mut caps = WAVEINCAPSW::default();
            if waveInGetDevCapsW(i as usize, &mut caps, size_of::<WAVEINCAPSW>() as u32) == 0 {
                let pname = caps.szPname;
                let end = pname.iter().position(|&c| c == 0).unwrap_or(pname.len());
                let name = String::from_utf16_lossy(&pname[..end]).trim().to_string();
                if name.eq_ignore_ascii_case(want) {
                    return i;
                }
            }
        }
    }
    WAVE_MAPPER
}

/// Compute normalized 0.0..=1.0 audio level from PCM16LE samples (dBFS curve).
pub fn rms_level(pcm: &[u8]) -> f32 {
    let samples = pcm.len() / 2;
    if samples == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0_f64;
    for pair in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
        sum_sq += s * s;
    }
    let rms = (sum_sq / samples as f64).sqrt();
    if rms <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 50.0) / 44.0).clamp(0.0, 1.0) as f32
}

/// Shared in-RAM acoustic echo canceller fed by WASAPI loopback and/or `VoicePlayer`.
pub type SharedAec = Arc<Mutex<AecFilter>>;

pub fn new_shared_aec() -> SharedAec {
    Arc::new(Mutex::new(AecFilter::default()))
}

/// Shared in-RAM desktop playback mixer for opt-in Live system audio sharing.
pub type SharedSystemMixer = Arc<Mutex<SystemAudioMixer>>;

pub fn new_shared_system_mixer() -> SharedSystemMixer {
    Arc::new(Mutex::new(SystemAudioMixer::default()))
}

/// Query current default Windows capture and render endpoint IDs via WASAPI.
/// Used for hot-plug detection (Bluetooth/USB audio switches) and `--doctor`.
pub fn default_audio_endpoints() -> (Option<String>, Option<String>) {
    // SAFETY: COM MTA read-only query; returned PWSTR endpoint IDs freed via CoTaskMemFree.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _com = ComGuard(hr.is_ok());
        if hr.is_err() && hr.0 != -2147417850i32 {
            return (None, None);
        }
        let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return (None, None);
        };
        let read_id = |flow| -> Option<String> {
            let dev = enumerator.GetDefaultAudioEndpoint(flow, eConsole).ok()?;
            let id_ptr = dev.GetId().ok()?;
            let text = id_ptr.to_string().ok();
            CoTaskMemFree(Some(id_ptr.0.cast()));
            text.filter(|s| !s.is_empty())
        };
        (read_id(eCapture), read_id(eRender))
    }
}

/// Lightweight check whether Windows WASAPI loopback render endpoint is reachable
/// (zero audio captured or transmitted; used by `--doctor`).
pub fn wasapi_loopback_available() -> bool {
    default_audio_endpoints().1.is_some()
}

struct ComGuard(bool);
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: pairs strictly with a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Optional Windows WASAPI loopback capture of system render output into `aec`
/// (strictly in RAM for echo cancellation) and/or opt-in `system_mixer` (when
/// the user explicitly enables Share System Audio during Live sessions).
struct LoopbackCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackCapture {
    fn start(aec: Option<SharedAec>, system_mixer: Option<SharedSystemMixer>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let thread = thread::spawn(move || {
            // SAFETY: COM MTA lifecycle owned strictly by this background thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let _com = ComGuard(hr.is_ok());
            if hr.is_err() && hr.0 != -2147417850i32
            /* RPC_E_CHANGED_MODE */
            {
                return;
            }
            // Reconnect up to 5 times if the active render endpoint is invalidated
            // mid-session (for example, headset unplugged or default output changed).
            // Exit immediately on initial setup failure (headless / no output device).
            for attempt in 0..=5 {
                match run_wasapi_loopback(&stop_bg, aec.as_ref(), system_mixer.as_ref()) {
                    Ok(()) | Err(LoopbackStop::InitFailed) => break,
                    Err(LoopbackStop::StreamLost) => {
                        if attempt == 5 || stop_bg.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Some(ref a) = aec
                            && let Ok(mut g) = a.lock()
                        {
                            g.reset();
                        }
                        if let Some(ref m) = system_mixer
                            && let Ok(mut g) = m.lock()
                        {
                            g.reset();
                        }
                        for _ in 0..6 {
                            if stop_bg.load(Ordering::Relaxed) {
                                return;
                            }
                            thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const SUBFORMAT_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];
const SUBFORMAT_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

#[derive(Clone, Copy)]
enum LoopbackFormat {
    Float32,
    Pcm16,
}

#[derive(Clone, Copy)]
enum LoopbackStop {
    InitFailed,
    StreamLost,
}

fn run_wasapi_loopback(
    stop: &AtomicBool,
    aec: Option<&SharedAec>,
    system_mixer: Option<&SharedSystemMixer>,
) -> Result<(), LoopbackStop> {
    // SAFETY: WASAPI COM calls on initialized thread; mix format pointer freed via CoTaskMemFree.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|_| LoopbackStop::InitFailed)?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|_| LoopbackStop::InitFailed)?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|_| LoopbackStop::InitFailed)?;
        let fmt_ptr = client.GetMixFormat().map_err(|_| LoopbackStop::InitFailed)?;
        if fmt_ptr.is_null() {
            return Err(LoopbackStop::InitFailed);
        }
        struct MixFmtGuard(*mut WAVEFORMATEX);
        impl Drop for MixFmtGuard {
            fn drop(&mut self) {
                unsafe { CoTaskMemFree(Some(self.0.cast())) };
            }
        }
        let _fmt_guard = MixFmtGuard(fmt_ptr);

        let fmt = *fmt_ptr;
        let channels = fmt.nChannels;
        let sample_rate = fmt.nSamplesPerSec;
        let bits = fmt.wBitsPerSample;
        let tag = fmt.wFormatTag;
        let kind = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG && bits == 32 {
            LoopbackFormat::Float32
        } else if tag == WAVE_FORMAT_PCM as u16 && bits == 16 {
            LoopbackFormat::Pcm16
        } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG && fmt.cbSize >= 22 {
            // SubFormat GUID sits at byte offset 24 inside WAVEFORMATEXTENSIBLE (18-byte WAVEFORMATEX + 6 bytes).
            let sub = core::slice::from_raw_parts((fmt_ptr as *const u8).add(24), 16);
            if sub == SUBFORMAT_IEEE_FLOAT && bits == 32 {
                LoopbackFormat::Float32
            } else if sub == SUBFORMAT_PCM && bits == 16 {
                LoopbackFormat::Pcm16
            } else {
                return Err(LoopbackStop::InitFailed);
            }
        } else {
            return Err(LoopbackStop::InitFailed);
        };
        if channels == 0 || sample_rate == 0 {
            return Err(LoopbackStop::InitFailed);
        }

        // 100 ms buffer in 100-ns REFERENCE_TIME units.
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000,
                0,
                fmt_ptr,
                None,
            )
            .map_err(|_| LoopbackStop::InitFailed)?;
        let capture: IAudioCaptureClient = client.GetService().map_err(|_| LoopbackStop::InitFailed)?;
        client.Start().map_err(|_| LoopbackStop::InitFailed)?;

        let mut scratch: Vec<f32> = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(std::time::Duration::from_millis(15));
            loop {
                let Ok(pkt_frames) = capture.GetNextPacketSize() else {
                    let _ = client.Stop();
                    return Err(LoopbackStop::StreamLost);
                };
                if pkt_frames == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = core::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                if capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_err()
                {
                    let _ = client.Stop();
                    return Err(LoopbackStop::StreamLost);
                }
                let n_samples = (num_frames as usize).saturating_mul(usize::from(channels));
                scratch.clear();
                // AUDCLNT_BUFFERFLAGS_SILENT = 0x2: treat as zeros without dereferencing garbage.
                if (flags & 0x2) != 0 || data_ptr.is_null() {
                    scratch.resize(n_samples, 0.0);
                } else {
                    match kind {
                        LoopbackFormat::Float32 => {
                            let bytes = core::slice::from_raw_parts(data_ptr, n_samples * 4);
                            scratch.reserve(n_samples);
                            for c in bytes.chunks_exact(4) {
                                scratch.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
                            }
                        }
                        LoopbackFormat::Pcm16 => {
                            let bytes = core::slice::from_raw_parts(data_ptr, n_samples * 2);
                            scratch.reserve(n_samples);
                            for c in bytes.chunks_exact(2) {
                                scratch.push(i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0);
                            }
                        }
                    }
                }
                let _ = capture.ReleaseBuffer(num_frames);
                if !scratch.is_empty() {
                    let resampled = resample_to_24k_mono(&scratch, sample_rate, channels);
                    if let Some(a) = aec
                        && let Ok(mut guard) = a.lock()
                    {
                        guard.push_reference_f32(&resampled);
                    }
                    if let Some(m) = system_mixer
                        && let Ok(mut guard) = m.lock()
                    {
                        guard.push_system_f32(&resampled);
                    }
                }
            }
        }
        let _ = client.Stop();
        Ok(())
    }
}

/// Live microphone capture streaming 24 kHz mono PCM16LE chunks with optional
/// WASAPI loopback reference & NLMS acoustic echo cancellation / barge-in.
pub struct MicCapture {
    stop: Arc<AtomicBool>,
    event: isize,
    thread: Option<JoinHandle<()>>,
    _loopback: Option<LoopbackCapture>,
}

impl MicCapture {
    pub fn start_with_aec(
        preferred_device: &str,
        echo_cancel: bool,
        shared_aec: Option<SharedAec>,
        on_barge_in: Option<Box<dyn FnMut() + Send>>,
        on_chunk: Box<dyn FnMut(Vec<u8>, f32) + Send>,
    ) -> Result<Self, String> {
        Self::start_with_options(preferred_device, echo_cancel, false, shared_aec, on_barge_in, on_chunk)
    }

    /// Start microphone capture with optional NLMS echo cancellation and optional
    /// opt-in desktop system-audio mixing (for Live mode "Share system audio").
    pub fn start_with_options(
        preferred_device: &str,
        echo_cancel: bool,
        share_system_audio: bool,
        shared_aec: Option<SharedAec>,
        mut on_barge_in: Option<Box<dyn FnMut() + Send>>,
        mut on_chunk: Box<dyn FnMut(Vec<u8>, f32) + Send>,
    ) -> Result<Self, String> {
        let dev_id = device_id_for(preferred_device);
        // SAFETY: manual-reset=false auto-reset event owned until thread exits.
        let event = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| format!("mic event: {e}"))?;
        let ev_raw = event.0 as isize;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let aec_for_thread = if echo_cancel {
            let aec = shared_aec.unwrap_or_else(new_shared_aec);
            if let Ok(mut g) = aec.lock() {
                g.reset();
            }
            Some(aec)
        } else {
            None
        };
        let mixer_for_thread = share_system_audio.then(new_shared_system_mixer);
        let loopback = if aec_for_thread.is_some() || mixer_for_thread.is_some() {
            Some(LoopbackCapture::start(aec_for_thread.clone(), mixer_for_thread.clone()))
        } else {
            None
        };

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let thread = thread::spawn(move || {
            let ev = HANDLE(ev_raw as *mut core::ffi::c_void);
            let fmt = pcm_format();
            let mut hwi = HWAVEIN::default();
            // SAFETY: WinMM capture lifecycle lives entirely on this thread.
            let open_res =
                unsafe { waveInOpen(Some(&mut hwi), dev_id, &fmt, Some(ev.0 as usize), None, CALLBACK_EVENT) };
            if open_res != 0 {
                let _ = ready_tx.send(Err(format!("microphone unavailable (WinMM error {open_res})")));
                return;
            }

            let mut bufs: Vec<Vec<u8>> = (0..RING_BUFFERS).map(|_| vec![0u8; CHUNK_BYTES]).collect();
            let mut hdrs: Vec<WAVEHDR> = bufs
                .iter_mut()
                .map(|b| WAVEHDR {
                    lpData: windows::core::PSTR(b.as_mut_ptr()),
                    dwBufferLength: b.len() as u32,
                    ..Default::default()
                })
                .collect();

            let mut start_err = None;
            unsafe {
                for hdr in &mut hdrs {
                    let pr = waveInPrepareHeader(hwi, hdr, size_of::<WAVEHDR>() as u32);
                    if pr != 0 {
                        start_err = Some(format!("microphone buffer prepare failed (WinMM error {pr})"));
                        break;
                    }
                    let ar = waveInAddBuffer(hwi, hdr, size_of::<WAVEHDR>() as u32);
                    if ar != 0 {
                        start_err = Some(format!("microphone queue failed (WinMM error {ar})"));
                        break;
                    }
                }
                if start_err.is_none() {
                    let sr = waveInStart(hwi);
                    if sr != 0 {
                        start_err = Some(format!("microphone start failed (WinMM error {sr})"));
                    }
                }
            }
            if let Some(err) = start_err {
                unsafe {
                    let _ = waveInReset(hwi);
                    for hdr in &mut hdrs {
                        let _ = waveInUnprepareHeader(hwi, hdr, size_of::<WAVEHDR>() as u32);
                    }
                    let _ = waveInClose(hwi);
                }
                let _ = ready_tx.send(Err(err));
                return;
            }
            let _ = ready_tx.send(Ok(()));

            let mut emit_done_buffers =
                |hdrs: &mut [WAVEHDR], bufs: &[Vec<u8>], next_idx: &mut usize, requeue: bool| {
                    // Drain strictly in circular FIFO order starting at `next_idx` so two
                    // buffers completing during one wakeup are never emitted out of order.
                    for _ in 0..hdrs.len() {
                        let idx = *next_idx;
                        if (hdrs[idx].dwFlags & WHDR_DONE) == 0 {
                            break;
                        }
                        let got = (hdrs[idx].dwBytesRecorded as usize).min(bufs[idx].len());
                        if got >= 2 {
                            let even = got - (got % 2);
                            let raw_chunk = &bufs[idx][..even];
                            let (mut chunk, barge_in) = if let Some(ref aec) = aec_for_thread
                                && let Ok(mut guard) = aec.lock()
                            {
                                guard.process_chunk(raw_chunk)
                            } else {
                                (raw_chunk.to_vec(), false)
                            };
                            if let Some(ref mixer) = mixer_for_thread
                                && let Ok(mut guard) = mixer.lock()
                            {
                                chunk = guard.mix_into_pcm16(&chunk, SystemAudioMixer::DEFAULT_GAIN);
                            }
                            if requeue
                                && barge_in
                                && let Some(ref mut cb) = on_barge_in
                            {
                                cb();
                            }
                            let level = rms_level(&chunk);
                            on_chunk(chunk, level);
                        }
                        hdrs[idx].dwBytesRecorded = 0;
                        if requeue {
                            unsafe {
                                let _ = waveInAddBuffer(hwi, &mut hdrs[idx], size_of::<WAVEHDR>() as u32);
                            }
                        }
                        *next_idx = (idx + 1) % hdrs.len();
                    }
                };

            let mut next_idx: usize = 0;
            while !stop_bg.load(Ordering::Relaxed) {
                unsafe {
                    WaitForSingleObject(ev, 60);
                }
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                emit_done_buffers(&mut hdrs, &bufs, &mut next_idx, true);
            }

            // Stop capture and flush the partially-filled current WinMM buffer so the
            // user's final 40-120 ms syllable is never clipped when releasing the key.
            unsafe {
                let _ = waveInStop(hwi);
                let _ = waveInReset(hwi);
            }
            emit_done_buffers(&mut hdrs, &bufs, &mut next_idx, false);
            unsafe {
                for hdr in &mut hdrs {
                    let _ = waveInUnprepareHeader(hwi, hdr, size_of::<WAVEHDR>() as u32);
                }
                let _ = waveInClose(hwi);
            }
        });

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                event: ev_raw,
                thread: Some(thread),
                _loopback: loopback,
            }),
            Ok(Err(e)) => {
                drop(loopback);
                let _ = thread.join();
                unsafe {
                    let _ = CloseHandle(HANDLE(ev_raw as *mut core::ffi::c_void));
                }
                Err(e)
            }
            Err(_) => {
                drop(loopback);
                let _ = thread.join();
                unsafe {
                    let _ = CloseHandle(HANDLE(ev_raw as *mut core::ffi::c_void));
                }
                Err("microphone failed to start".into())
            }
        }
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self._loopback = None;
        if let Some(t) = self.thread.take() {
            // SAFETY: event handle is owned by MicCapture and closed only after thread joins.
            let h = HANDLE(self.event as *mut core::ffi::c_void);
            unsafe {
                let _ = SetEvent(h);
            }
            let _ = t.join();
            unsafe {
                let _ = CloseHandle(h);
            }
            self.event = 0;
        }
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

enum PlayerMsg {
    Play {
        pcm: Vec<u8>,
        gate: Option<(Arc<AtomicU64>, u64)>,
    },
    Flush,
    Shutdown,
}

/// Streaming 24 kHz mono PCM16LE audio player (Live `voice.out` and OpenAI TTS).
#[derive(Clone)]
pub struct VoicePlayer {
    tx: Sender<PlayerMsg>,
    playing: Arc<AtomicBool>,
}

struct ActiveBuffer {
    _data: Box<[u8]>,
    hdr: Box<WAVEHDR>,
}

impl VoicePlayer {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<PlayerMsg>();
        let playing = Arc::new(AtomicBool::new(false));
        let playing_bg = playing.clone();
        thread::spawn(move || {
            let mut hwo: Option<HWAVEOUT> = None;
            let mut active: VecDeque<ActiveBuffer> = VecDeque::new();

            let open_device = |hwo: &mut Option<HWAVEOUT>| {
                if hwo.is_some() {
                    return true;
                }
                let fmt = pcm_format();
                let mut handle = HWAVEOUT::default();
                // SAFETY: open default wave output device.
                let res = unsafe {
                    waveOutOpen(
                        Some(&mut handle),
                        WAVE_MAPPER,
                        &fmt,
                        None,
                        None,
                        windows::Win32::Media::Audio::MIDI_WAVE_OPEN_TYPE(0),
                    )
                };
                if res == 0 {
                    *hwo = Some(handle);
                    true
                } else {
                    false
                }
            };

            let reclaim = |hwo: HWAVEOUT, active: &mut VecDeque<ActiveBuffer>| {
                while let Some(front) = active.front() {
                    if (front.hdr.dwFlags & WHDR_DONE) == 0 {
                        break;
                    }
                    let mut done = active.pop_front().unwrap();
                    unsafe {
                        let _ = waveOutUnprepareHeader(hwo, &mut *done.hdr, size_of::<WAVEHDR>() as u32);
                    }
                }
            };

            let flush_all = |hwo: &mut Option<HWAVEOUT>, active: &mut VecDeque<ActiveBuffer>| {
                if let Some(handle) = *hwo {
                    unsafe {
                        let _ = waveOutReset(handle);
                        while let Some(mut buf) = active.pop_front() {
                            let _ = waveOutUnprepareHeader(handle, &mut *buf.hdr, size_of::<WAVEHDR>() as u32);
                        }
                    }
                }
            };

            let mut idle_ticks = 0u32;
            loop {
                let msg = match rx.recv_timeout(std::time::Duration::from_millis(40)) {
                    Ok(m) => m,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(handle) = hwo {
                            reclaim(handle, &mut active);
                            playing_bg.store(!active.is_empty(), Ordering::Relaxed);
                            if active.is_empty() {
                                idle_ticks = idle_ticks.saturating_add(1);
                                // Release the output device after ~5 seconds of silence.
                                if idle_ticks >= 125
                                    && let Some(h) = hwo.take()
                                {
                                    unsafe {
                                        let _ = waveOutClose(h);
                                    }
                                    idle_ticks = 0;
                                }
                            } else {
                                idle_ticks = 0;
                            }
                        } else {
                            playing_bg.store(false, Ordering::Relaxed);
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                match msg {
                    PlayerMsg::Play { pcm, gate } => {
                        if let Some((ref epoch_ref, expected)) = gate
                            && epoch_ref.load(Ordering::SeqCst) != expected
                        {
                            playing_bg.store(!active.is_empty(), Ordering::Relaxed);
                            continue;
                        }
                        if pcm.len() < 2 {
                            playing_bg.store(!active.is_empty(), Ordering::Relaxed);
                            continue;
                        }
                        idle_ticks = 0;
                        let even = pcm.len() - (pcm.len() % 2);
                        if !open_device(&mut hwo) {
                            playing_bg.store(false, Ordering::Relaxed);
                            continue;
                        }
                        let handle = hwo.unwrap();
                        reclaim(handle, &mut active);
                        if active.len() >= 256 {
                            // Guard against unbounded memory if the audio endpoint stalls.
                            flush_all(&mut hwo, &mut active);
                        }
                        let Some(handle) = hwo else { continue };
                        let mut data = pcm[..even].to_vec().into_boxed_slice();
                        let mut hdr = Box::new(WAVEHDR {
                            lpData: windows::core::PSTR(data.as_mut_ptr()),
                            dwBufferLength: data.len() as u32,
                            ..Default::default()
                        });
                        let mut write_failed = false;
                        unsafe {
                            if waveOutPrepareHeader(handle, &mut *hdr, size_of::<WAVEHDR>() as u32) == 0 {
                                if waveOutWrite(handle, &mut *hdr, size_of::<WAVEHDR>() as u32) == 0 {
                                    active.push_back(ActiveBuffer { _data: data, hdr });
                                } else {
                                    let _ = waveOutUnprepareHeader(handle, &mut *hdr, size_of::<WAVEHDR>() as u32);
                                    write_failed = true;
                                }
                            } else {
                                write_failed = true;
                            }
                        }
                        if write_failed {
                            // Endpoint disconnected or invalidated (e.g. headset unplugged):
                            // close and let the next chunk reopen the current default device.
                            flush_all(&mut hwo, &mut active);
                            if let Some(h) = hwo.take() {
                                unsafe {
                                    let _ = waveOutClose(h);
                                }
                            }
                        }
                        playing_bg.store(!active.is_empty(), Ordering::Relaxed);
                    }
                    PlayerMsg::Flush => {
                        flush_all(&mut hwo, &mut active);
                        playing_bg.store(false, Ordering::Relaxed);
                    }
                    PlayerMsg::Shutdown => {
                        flush_all(&mut hwo, &mut active);
                        playing_bg.store(false, Ordering::Relaxed);
                        if let Some(handle) = hwo.take() {
                            unsafe {
                                let _ = waveOutClose(handle);
                            }
                        }
                        break;
                    }
                }
            }
            flush_all(&mut hwo, &mut active);
            playing_bg.store(false, Ordering::Relaxed);
            if let Some(handle) = hwo.take() {
                unsafe {
                    let _ = waveOutClose(handle);
                }
            }
        });
        Self { tx, playing }
    }

    /// True while audio buffers are actively queued/playing on the output device.
    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn play(&self, pcm: Vec<u8>) {
        if pcm.len() >= 2 {
            self.playing.store(true, Ordering::Relaxed);
            let _ = self.tx.send(PlayerMsg::Play { pcm, gate: None });
        }
    }

    /// Queue PCM only if `epoch_ref` still matches `expected` both now and when
    /// the audio worker thread dequeues the buffer (prevents post-stop/barge-in audio leaks).
    pub fn play_gated(&self, pcm: Vec<u8>, epoch_ref: Arc<AtomicU64>, expected: u64) {
        if pcm.len() >= 2 && epoch_ref.load(Ordering::SeqCst) == expected {
            self.playing.store(true, Ordering::Relaxed);
            let _ = self.tx.send(PlayerMsg::Play {
                pcm,
                gate: Some((epoch_ref, expected)),
            });
        }
    }

    pub fn flush(&self) {
        self.playing.store(false, Ordering::Relaxed);
        let _ = self.tx.send(PlayerMsg::Flush);
    }

    pub fn shutdown(&self) {
        self.playing.store(false, Ordering::Relaxed);
        let _ = self.tx.send(PlayerMsg::Shutdown);
    }
}
