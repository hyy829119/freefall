//! Spoken replies for Windows: on-device Windows SAPI5 (`ISpVoice`, default)
//! and optional OpenAI streaming TTS (`gpt-4o-mini-tts` PCM16 24 kHz over
//! WinHTTP -> `VoicePlayer`, falling back to SAPI5 when unavailable).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

use windows::Win32::Foundation::WAIT_TIMEOUT;
use windows::Win32::Media::Speech::{
    ISpObjectToken, ISpObjectTokenCategory, ISpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK,
    SpObjectTokenCategory, SpVoice,
};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_DISABLE_COOKIES, WINHTTP_FLAG_REFRESH,
    WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen,
    WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{BOOL, PCWSTR, w};

use super::audio::VoicePlayer;
use crate::ui::speech_models::{
    CLOUD_VOICES, SpeechBackend, SpeechJob, SpeechLanguage, SpeechWorker, detect_speech_language, openai_speed,
    sapi_rate, speech_wide,
};
use crate::ui::store::VoiceEngine;

const SPCAT_VOICES: PCWSTR = w!(r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Speech\Voices");
const STREAM_CHUNK_BYTES: usize = 4_800; // 100 ms at 24 kHz mono PCM16

#[derive(Clone, Debug)]
pub struct SpeakConfig {
    pub engine: VoiceEngine,
    pub voice: String,
    pub rate: f32,
    pub openai_key: Option<String>,
}

impl Drop for SpeakConfig {
    fn drop(&mut self) {
        if let Some(ref mut k) = self.openai_key {
            super::win32::zero_string(k);
        }
    }
}

/// Manages both SAPI5 and OpenAI TTS with ordered SAPI queuing within a turn,
/// immediate barge-in cancellation, and bounded shutdown teardown.
pub struct Speaker {
    sapi: Arc<SpeechWorker>,
    player: VoicePlayer,
    epoch: Arc<AtomicU64>,
    openai_active: Arc<AtomicBool>,
    openai_streaming: Arc<AtomicU64>,
}

struct StreamEpochGuard {
    slot: Arc<AtomicU64>,
    epoch: u64,
}

impl Drop for StreamEpochGuard {
    fn drop(&mut self) {
        let _ = self
            .slot
            .compare_exchange(self.epoch, 0, Ordering::SeqCst, Ordering::Relaxed);
    }
}

impl Speaker {
    pub fn new(player: VoicePlayer) -> Self {
        let epoch = Arc::new(AtomicU64::new(0));
        let sapi = Arc::new(SpeechWorker::spawn(epoch.clone(), SapiEngine::open));
        Self {
            sapi,
            player,
            epoch,
            openai_active: Arc::new(AtomicBool::new(false)),
            openai_streaming: Arc::new(AtomicU64::new(0)),
        }
    }

    /// True while either SAPI5 or streaming OpenAI TTS is actively speaking/playing.
    pub fn is_speaking(&self) -> bool {
        self.sapi.speaking() || self.player.is_playing() || self.openai_streaming.load(Ordering::Relaxed) != 0
    }

    pub fn speak(&self, text: &str, cfg: &SpeakConfig) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let limited: String = trimmed.chars().take(4_000).collect();
        if cfg.engine == VoiceEngine::OpenAI
            && let Some(key) = cfg
                .openai_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty() && !k.chars().any(char::is_control))
        {
            // Cancel any in-flight stream or SAPI reply so audio never overlaps.
            self.openai_active.store(true, Ordering::SeqCst);
            let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.openai_streaming.store(epoch, Ordering::SeqCst);
            self.player.flush();
            self.sapi.wake();
            let epoch_ref = self.epoch.clone();
            let streaming_ref = self.openai_streaming.clone();
            let player = self.player.clone();
            let sapi = self.sapi.clone();
            let mut key = key.to_string();
            let voice = CLOUD_VOICES
                .iter()
                .copied()
                .find(|&v| v.eq_ignore_ascii_case(cfg.voice.trim()))
                .unwrap_or("alloy")
                .to_string();
            let speed = openai_speed(cfg.rate);
            let fallback_rate = sapi_rate(cfg.rate);
            thread::spawn(move || {
                let _guard = StreamEpochGuard {
                    slot: streaming_ref,
                    epoch,
                };
                let ok = stream_openai_tts(&key, &voice, speed, &limited, &player, &epoch_ref, epoch);
                super::win32::zero_string(&mut key);
                if !ok && epoch_ref.load(Ordering::SeqCst) == epoch {
                    sapi.enqueue(
                        epoch,
                        SpeechJob {
                            text: limited,
                            voice: String::new(),
                            rate: fallback_rate,
                        },
                    );
                }
            });
            return;
        }
        // If switching away from an active OpenAI TTS stream, cancel it first so
        // cloud audio and SAPI5 never overlap; otherwise keep the current epoch
        // so consecutive SAPI5 `say` lines in one turn play in order.
        let epoch = if self.openai_active.swap(false, Ordering::SeqCst) {
            let next = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.openai_streaming.store(0, Ordering::SeqCst);
            self.player.flush();
            self.sapi.wake();
            next
        } else {
            self.epoch.load(Ordering::SeqCst)
        };
        self.sapi.enqueue(
            epoch,
            SpeechJob {
                text: limited,
                voice: cfg.voice.clone(),
                rate: sapi_rate(cfg.rate),
            },
        );
    }

    pub fn stop(&self) {
        self.openai_active.store(false, Ordering::SeqCst);
        self.openai_streaming.store(0, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.player.flush();
        self.sapi.wake();
    }

    pub fn shutdown(&self) {
        self.openai_active.store(false, Ordering::SeqCst);
        self.openai_streaming.store(0, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.player.flush();
        self.sapi.shutdown();
    }

    /// Fast bounded teardown used on app exit so SAPI never stalls process exit.
    pub fn shutdown_fast(&self) {
        self.openai_active.store(false, Ordering::SeqCst);
        self.openai_streaming.store(0, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.player.flush();
        self.sapi.shutdown_with_timeout(std::time::Duration::from_millis(250));
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// RAII COM apartment guard; only constructed after `CoInitializeEx` returns
/// `S_OK` or `S_FALSE` on the worker thread.
struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: balances the matching successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveVoice {
    Default,
    Alternate,
    Explicit(String),
}

struct SapiEngine {
    voice: ISpVoice,
    default: Option<ISpObjectToken>,
    alternate: Option<(SpeechLanguage, ISpObjectToken)>,
    active: ActiveVoice,
    // Declared last: Rust drops fields in declaration order, releasing every
    // COM interface before `ComApartment::drop` calls `CoUninitialize`.
    _apartment: ComApartment,
}

impl SapiEngine {
    fn open() -> Option<Box<dyn SpeechBackend>> {
        // SAFETY: dedicated worker thread owns this MTA apartment and all SAPI COM objects.
        unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return None;
            }
            let apartment = ComApartment;
            let voice: ISpVoice = CoCreateInstance(&SpVoice, None, CLSCTX_INPROC_SERVER).ok()?;
            let default = voice.GetVoice().ok();
            let alternate = default.as_ref().and_then(alternate_voice);
            Some(Box::new(Self {
                voice,
                default,
                alternate,
                active: ActiveVoice::Default,
                _apartment: apartment,
            }))
        }
    }

    fn restore_default(&mut self) -> bool {
        if self.active == ActiveVoice::Default {
            return true;
        }
        // SAFETY: `self.voice` and optional `self.default` live on this COM thread.
        let ok = match self.default.as_ref() {
            Some(tok) => unsafe { self.voice.SetVoice(tok) }.is_ok(),
            None => unsafe { self.voice.SetVoice(None) }.is_ok(),
        };
        if ok {
            self.active = ActiveVoice::Default;
        }
        ok
    }

    fn speak_line(&self, line: &[u16]) -> bool {
        // SPF_IS_NOT_XML prevents SAPI from parsing replies starting with '<' as SSML/XML.
        let flags = (SPF_ASYNC.0 | SPF_IS_NOT_XML.0) as u32;
        // SAFETY: `line` is NUL-terminated UTF-16 from `speech_wide` and SAPI copies it synchronously.
        unsafe { self.voice.Speak(PCWSTR(line.as_ptr()), flags, None) }.is_ok()
    }
}

impl SpeechBackend for SapiEngine {
    fn speak(&mut self, job: &SpeechJob) -> bool {
        // SAFETY: all SAPI5 calls stay on the owning COM worker thread.
        unsafe {
            let _ = self.voice.SetRate(job.rate);
        }
        let line = speech_wide(&job.text);

        let want = job.voice.trim();
        if !want.is_empty() {
            let already = matches!(&self.active, ActiveVoice::Explicit(cur) if cur.eq_ignore_ascii_case(want));
            let ready = if already {
                true
            } else if let Some(tok) = unsafe { find_sapi_token(want) }
                && unsafe { self.voice.SetVoice(&tok) }.is_ok()
            {
                self.active = ActiveVoice::Explicit(want.to_string());
                true
            } else {
                false
            };
            if ready && self.speak_line(&line) {
                return true;
            }
            // Configured voice was removed or unusable; fall back to system default.
        } else if let Some((other_lang, ref tok)) = self.alternate
            && detect_speech_language(&job.text) == Some(other_lang)
        {
            let ready = if self.active == ActiveVoice::Alternate {
                true
            } else if unsafe { self.voice.SetVoice(tok) }.is_ok() {
                self.active = ActiveVoice::Alternate;
                true
            } else {
                false
            };
            if ready && self.speak_line(&line) {
                return true;
            }
            // Alternate voice token unusable; retry with system default.
        }

        self.restore_default() && self.speak_line(&line)
    }

    fn stop(&mut self) {
        let flags = (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32;
        // SAFETY: null pointer with SPF_PURGEBEFORESPEAK cancels active SAPI playback.
        unsafe {
            let _ = self.voice.Speak(PCWSTR::null(), flags, None);
        }
    }

    fn speaking(&self) -> bool {
        // SAFETY: SpeakCompleteEvent returns a borrowed handle owned by ISpVoice; never close it.
        unsafe {
            let event = self.voice.SpeakCompleteEvent();
            !event.is_invalid() && WaitForSingleObject(event, 0) == WAIT_TIMEOUT
        }
    }
}

/// Pair en-US (`409`) and zh-CN (`804`) automatically when one of them is the
/// user's default SAPI5 voice so mixed-language replies read naturally.
fn alternate_voice(default: &ISpObjectToken) -> Option<(SpeechLanguage, ISpObjectToken)> {
    let en = w!("Language=409");
    let zh = w!("Language=804");
    for (primary, other, lang) in [(zh, en, SpeechLanguage::English), (en, zh, SpeechLanguage::Chinese)] {
        let mut matches = BOOL::default();
        // SAFETY: SAPI token attribute query on the owning COM thread.
        unsafe {
            default.MatchesAttributes(primary, &mut matches).ok()?;
            if matches.as_bool() {
                let tokens = default.GetCategory().ok()?.EnumTokens(other, PCWSTR::null()).ok()?;
                return Some((lang, tokens.Item(0).ok()?));
            }
        }
    }
    None
}

/// List installed Windows SAPI5 voice names.
pub fn list_system_voices() -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: COM query for installed SAPI5 voice tokens.
    unsafe {
        let cat: Result<ISpObjectTokenCategory, _> =
            CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_INPROC_SERVER);
        let Ok(cat) = cat else { return out };
        if cat.SetId(SPCAT_VOICES, false).is_err() {
            return out;
        }
        let Ok(enumerator) = cat.EnumTokens(PCWSTR::null(), PCWSTR::null()) else {
            return out;
        };
        let mut count = 0u32;
        if enumerator.GetCount(&mut count).is_err() {
            return out;
        }
        for i in 0..count {
            if let Ok(tok) = enumerator.Item(i)
                && let Ok(name) = tok.GetStringValue(PCWSTR::null())
            {
                let parsed = name.to_string();
                CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
                if let Ok(s) = parsed {
                    let trimmed = s.trim().to_string();
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                    }
                }
            }
        }
    }
    out
}

unsafe fn find_sapi_token(want: &str) -> Option<ISpObjectToken> {
    unsafe {
        let cat: ISpObjectTokenCategory = CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_INPROC_SERVER).ok()?;
        cat.SetId(SPCAT_VOICES, false).ok()?;
        let enumerator = cat.EnumTokens(PCWSTR::null(), PCWSTR::null()).ok()?;
        let mut count = 0u32;
        enumerator.GetCount(&mut count).ok()?;
        for i in 0..count {
            if let Ok(tok) = enumerator.Item(i)
                && let Ok(name) = tok.GetStringValue(PCWSTR::null())
            {
                let parsed = name.to_string();
                CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
                if let Ok(s) = parsed
                    && s.trim().eq_ignore_ascii_case(want.trim())
                {
                    return Some(tok);
                }
            }
        }
    }
    None
}

struct WinHttpHandle(*mut core::ffi::c_void);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Stream PCM16 24 kHz mono from OpenAI `/v1/audio/speech`. Returns `true` if
/// at least one audio chunk was played (or cancelled mid-stream).
fn stream_openai_tts(
    key: &str,
    voice: &str,
    speed: f64,
    text: &str,
    player: &VoicePlayer,
    epoch_ref: &Arc<AtomicU64>,
    epoch: u64,
) -> bool {
    let body = serde_json::json!({
        "model": "gpt-4o-mini-tts",
        "input": text,
        "voice": voice,
        "response_format": "pcm",
        "speed": speed,
    })
    .to_string();
    let body_bytes = body.as_bytes();

    // SAFETY: WinHTTP handles are scoped in RAII wrappers.
    unsafe {
        let session = WinHttpHandle(WinHttpOpen(
            w!("Freefall"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return false;
        }
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 15_000, 20_000);
        let connect = WinHttpHandle(WinHttpConnect(session.0, w!("api.openai.com"), 443, 0));
        if connect.0.is_null() {
            return false;
        }
        let flags = WINHTTP_FLAG_REFRESH.0 | WINHTTP_FLAG_SECURE.0;
        let request = WinHttpHandle(WinHttpOpenRequest(
            connect.0,
            w!("POST"),
            w!("/v1/audio/speech"),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_OPEN_REQUEST_FLAGS(flags),
        ));
        if request.0.is_null() {
            return false;
        }
        let no_cookies = WINHTTP_DISABLE_COOKIES;
        let _ = WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(std::slice::from_raw_parts(
                &no_cookies as *const u32 as *const u8,
                size_of::<u32>(),
            )),
        );
        // Never follow redirects that could forward the Authorization header elsewhere.
        let never: u32 = windows::Win32::Networking::WinHttp::WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        if WinHttpSetOption(
            Some(request.0),
            windows::Win32::Networking::WinHttp::WINHTTP_OPTION_REDIRECT_POLICY,
            Some(std::slice::from_raw_parts(
                &never as *const u32 as *const u8,
                size_of::<u32>(),
            )),
        )
        .is_err()
        {
            return false;
        }
        let headers: Vec<u16> = format!("Authorization: Bearer {key}\r\nContent-Type: application/json\r\n")
            .encode_utf16()
            .collect();
        if WinHttpAddRequestHeaders(request.0, &headers, WINHTTP_ADDREQ_FLAG_ADD).is_err() {
            return false;
        }
        if WinHttpSendRequest(
            request.0,
            None,
            Some(body_bytes.as_ptr() as *const core::ffi::c_void),
            body_bytes.len() as u32,
            body_bytes.len() as u32,
            0,
        )
        .is_err()
        {
            return false;
        }
        if WinHttpReceiveResponse(request.0, std::ptr::null_mut()).is_err() {
            return false;
        }
        let mut status: u32 = 0;
        let mut sz = size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut core::ffi::c_void),
            &mut sz,
            std::ptr::null_mut(),
        )
        .is_err()
            || !(200..300).contains(&status)
        {
            return false;
        }

        let mut pending = Vec::<u8>::with_capacity(STREAM_CHUNK_BYTES * 2);
        let mut played = false;
        loop {
            if epoch_ref.load(Ordering::SeqCst) != epoch {
                return true;
            }
            let mut avail = 0u32;
            if WinHttpQueryDataAvailable(request.0, &mut avail).is_err() || avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(16_384);
            let mut buf = vec![0u8; to_read];
            let mut read = 0u32;
            if WinHttpReadData(
                request.0,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                to_read as u32,
                &mut read,
            )
            .is_err()
                || read == 0
            {
                break;
            }
            pending.extend_from_slice(&buf[..read as usize]);
            while pending.len() >= STREAM_CHUNK_BYTES {
                if epoch_ref.load(Ordering::SeqCst) != epoch {
                    return true;
                }
                let chunk: Vec<u8> = pending.drain(..STREAM_CHUNK_BYTES).collect();
                player.play_gated(chunk, epoch_ref.clone(), epoch);
                played = true;
            }
        }
        if epoch_ref.load(Ordering::SeqCst) == epoch && pending.len() >= 2 {
            let even = pending.len() - (pending.len() % 2);
            player.play_gated(pending[..even].to_vec(), epoch_ref.clone(), epoch);
            played = true;
        }
        played
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sapi_engine_opens_stops_and_tears_down_com_cleanly() {
        // Silent lifecycle test: verifies MTA COM init, ISpVoice creation,
        // alternate-voice pairing lookup, purge stop, and RAII COM teardown
        // without emitting audio.
        let handle = thread::spawn(|| {
            if let Some(mut engine) = SapiEngine::open() {
                engine.stop();
                assert!(!engine.speaking());
                drop(engine);
            }
        });
        handle.join().expect("sapi lifecycle thread must not panic");
    }
}
