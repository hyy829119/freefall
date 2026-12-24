//! Settings > Voice tab layout (local ASR, Live Realtime, cloud STT, TTS, mic test, vocabulary).

use super::{Ctl, Facts, Form, Trailing, View};
use crate::ui::brain::{self, LOCAL_SPEECH_MODELS};
use crate::ui::draw::{FieldId, Hit, Setting};
use crate::ui::model::Model;
use crate::ui::speech_models::SpeechModelState;
use crate::ui::store::{Settings, VoiceEngine, VoiceSttProvider};
use crate::ui::theme::Palette;
use crate::ui::vocab::MicTestState;

pub(super) fn layout(f: &mut Form<'_>, settings: &Settings, model: &Model, facts: &Facts<'_>, v: &View, p: &Palette) {
    let mic_label = settings
        .microphone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("System default");
    section!(f, "Voice", {
        f.row(
            "Microphone",
            Some("The microphone opens while you hold the talk keys, and stays open while Live is on."),
            Trailing::Controls(vec![Ctl::Popup {
                text: mic_label,
                w: 190.0,
                mono: false,
                hit: Hit::PickMicrophone,
            }]),
        );
        f.row("Format", None, Trailing::Text("24 kHz mono, 40 ms chunks"));
        if settings.voice_stays_local() {
            if settings.local_live_voice {
                let active_local_name = LOCAL_SPEECH_MODELS
                    .iter()
                    .find(|sm| sm.id == settings.speech_model)
                    .map(|sm| sm.name);
                let local_live_note = match active_local_name {
                    Some(name) => format!("Using {name} for hands-free Live voice (audio stays on this PC)."),
                    None => "Using your on-device speech model for hands-free Live voice (audio stays on this PC)."
                        .to_string(),
                };
                f.row(
                    "Live voice",
                    Some(&local_live_note),
                    Trailing::Controls(vec![Ctl::Status {
                        text: "On-device live",
                        dot: p.landed,
                    }]),
                );
            } else {
                f.row(
                    "Live voice",
                    Some("Paused while Voice stays on this PC is on. Turn on Allow local Live voice below for hands-free local voice."),
                    Trailing::Text("Paused"),
                );
            }
        } else {
            let live_label = brain::live_provider_label(&settings.live_provider);
            let live_key_saved = (facts.key_saved)(brain::LIVE_API_KEY_ACCOUNT);
            let live_custom_dirty = settings.has_custom_live_config(live_key_saved)
                || v.live_url_draft.is_some()
                || v.live_model_draft.is_some()
                || v.live_url_error.is_some();
            let mut live_ctls = vec![Ctl::Popup {
                text: live_label,
                w: 210.0,
                mono: false,
                hit: Hit::PickLiveProvider,
            }];
            if settings.is_custom_live() && live_custom_dirty {
                live_ctls.push(Ctl::Button {
                    text: "Reset",
                    hit: Hit::ResetLiveCustom,
                    enabled: true,
                });
            }
            let live_note = if settings.is_custom_live() {
                "Full-duplex Live mode via your own OpenAI Realtime server (separate from Cloud STT below)."
            } else {
                "Full-duplex Live mode. Uses the official endpoint and key from Settings > Models > API keys (separate from Cloud STT below)."
            };
            f.row("Live voice", Some(live_note), Trailing::Controls(live_ctls));
            if settings.is_custom_live() {
                let live_url_val = v.live_url_draft.as_deref().unwrap_or(&settings.live_url);
                let live_model_val = v.live_model_draft.as_deref().unwrap_or(&settings.live_model);
                f.row(
                    "Live API URL",
                    Some("Supports https://, wss://, or ws:// (e.g. vLLM-Omni /v1/realtime)."),
                    Trailing::Controls(vec![Ctl::Field {
                        id: FieldId::LiveUrl,
                        w: 310.0,
                        secret: false,
                        mono: true,
                        placeholder: "ws://127.0.0.1:8091/v1/realtime",
                        value: live_url_val,
                    }]),
                );
                if let Some(err) = v.live_url_error.as_deref() {
                    f.error_row(err);
                }
                f.row(
                    "Allow HTTP (unencrypted)",
                    Some("Allow http:// or ws:// for private or LAN Live servers. Leave off to require https:// or wss://."),
                    Trailing::Switch(settings.live_allow_http, Some(Setting::LiveAllowHttp)),
                );
                f.row(
                    "Live model",
                    Some("Model name served by your Realtime endpoint (e.g. openbmb/MiniCPM-o-4_5)."),
                    Trailing::Controls(vec![Ctl::Field {
                        id: FieldId::LiveModel,
                        w: 310.0,
                        secret: false,
                        mono: true,
                        placeholder: "openbmb/MiniCPM-o-4_5",
                        value: live_model_val,
                    }]),
                );
                if live_key_saved && !v.live_key_draft.replacing {
                    f.row(
                        "Live API key",
                        Some("Saved in Credential Manager"),
                        Trailing::Controls(vec![
                            Ctl::Button {
                                text: "Replace",
                                hit: Hit::ReplaceLiveKey,
                                enabled: true,
                            },
                            Ctl::Button {
                                text: "Remove",
                                hit: Hit::RemoveLiveKey,
                                enabled: true,
                            },
                        ]),
                    );
                } else {
                    let mut key_ctls = vec![
                        Ctl::Field {
                            id: FieldId::LiveKey,
                            w: if live_key_saved { 142.0 } else { 204.0 },
                            secret: true,
                            mono: false,
                            placeholder: "Paste the key",
                            value: &v.live_key_draft.value,
                        },
                        Ctl::Button {
                            text: "Save",
                            hit: Hit::SaveLiveKey,
                            enabled: v.live_key_draft.can_save(),
                        },
                    ];
                    if live_key_saved {
                        key_ctls.push(Ctl::Button {
                            text: "Cancel",
                            hit: Hit::CancelLiveKeyReplace,
                            enabled: true,
                        });
                    }
                    f.row(
                        "Live API key",
                        Some("Optional. Leave blank for unauthenticated local servers or to reuse CUSTOM_OPENAPI_KEY."),
                        Trailing::Controls(key_ctls),
                    );
                }
                if v.live_key_draft.save_failed {
                    f.row("Could not save to Credential Manager. Try again.", None, Trailing::None);
                }
            }
        }
        f.row(
            "Filter speaker echo (AEC)",
            Some("Cancels PC audio during voice capture and lets you interrupt spoken replies by speaking."),
            Trailing::Switch(settings.echo_cancel, Some(Setting::EchoCancel)),
        );
        let share_sys_note = if settings.share_system_audio && settings.voice_stays_local() {
            "Paused while Voice stays on this PC is on (only applies to cloud Live sessions)."
        } else {
            "Opt-in: mixes desktop playback audio into Live sessions so the model can hear meetings or videos."
        };
        f.row(
            "Share system audio in Live",
            Some(share_sys_note),
            Trailing::Switch(settings.share_system_audio, Some(Setting::ShareSystemAudio)),
        );
        let mic_busy_elsewhere = !facts.mic_test.is_recording() && (model.listening || model.live);
        let mic_test_note = match facts.mic_test {
            MicTestState::Idle if mic_busy_elsewhere => {
                "Stop Live or voice capture before running a microphone test.".to_string()
            }
            MicTestState::Idle => {
                "Records up to 6 seconds and shows what was heard. Never clicks or types.".to_string()
            }
            MicTestState::Recording => "Listening\u{2026} speak a short phrase, or click Stop test.".to_string(),
            MicTestState::Transcribing => "Transcribing microphone test\u{2026}".to_string(),
            MicTestState::Heard { text, ms } => format!("Heard: \u{201C}{text}\u{201D} ({ms} ms)"),
            MicTestState::Ignored { reason, ms } => {
                format!("Filtered ({reason}, {ms} ms) — no command triggered.")
            }
            MicTestState::Failed(err) => err.clone(),
        };
        let mut mic_ctls = vec![Ctl::Button {
            text: if facts.mic_test.is_recording() {
                "Stop test"
            } else {
                "Test mic"
            },
            hit: Hit::MicTestToggle,
            enabled: !matches!(facts.mic_test, MicTestState::Transcribing) && !mic_busy_elsewhere,
        }];
        if facts.mic_test.last_heard().is_some() {
            mic_ctls.push(Ctl::Button {
                text: "Use in vocab",
                hit: Hit::MicTestUseVocab,
                enabled: true,
            });
        }
        f.row("Microphone test", Some(&mic_test_note), Trailing::Controls(mic_ctls));
    });
    let lang_name = brain::VOICE_LANGUAGES
        .iter()
        .find(|(code, _)| *code == settings.voice_language)
        .map(|(_, name)| *name)
        .unwrap_or("Automatic");
    section!(f, "Speech to text", {
        let voice_local_note = if settings.local_live_voice {
            "Your speech is turned into text on this PC, never sent to a cloud service. Local Live voice is enabled."
        } else {
            "Your speech is turned into text on this PC, never sent to a cloud service. Live mode stays off while this is on."
        };
        f.row(
            "Voice stays on this PC",
            Some(voice_local_note),
            Trailing::Switch(settings.voice_stays_local(), Some(Setting::VoiceLocal)),
        );
        f.row(
            "Language",
            Some("The language you speak. Applies to the brain Freefall starts."),
            Trailing::Controls(vec![Ctl::Popup {
                text: lang_name,
                w: 150.0,
                mono: false,
                hit: Hit::PickVoiceLanguage,
            }]),
        );
    });
    let voice_key_saved = (facts.key_saved)(brain::VOICE_STT_KEY_ACCOUNT);
    let stt_custom = settings.has_custom_cloud_stt(voice_key_saved)
        || settings.voice_stt_allow_http
        || v.voice_stt_url_draft.is_some()
        || v.voice_stt_model_draft.is_some()
        || v.voice_stt_url_error.is_some();
    if settings.voice_stays_local() {
        section!(f, "Cloud speech-to-text (non-Live)", {
            let trailing = if stt_custom {
                Trailing::Controls(vec![Ctl::Button {
                    text: "Reset",
                    hit: Hit::ResetVoiceStt,
                    enabled: true,
                }])
            } else {
                Trailing::Text("Paused")
            };
            f.row("Status", Some("Paused while Voice stays on this PC is on."), trailing);
        });
    } else {
        let stt_note =
            "Used only for push-to-talk / non-Live voice commands and mic test. Does not affect Live voice above.";
        let mut provider_ctls = vec![Ctl::Popup {
            text: settings.voice_stt_provider.title(),
            w: 170.0,
            mono: false,
            hit: Hit::PickVoiceSttProvider,
        }];
        if stt_custom {
            provider_ctls.push(Ctl::Button {
                text: "Reset",
                hit: Hit::ResetVoiceStt,
                enabled: true,
            });
        }
        let url_value = v.voice_stt_url_draft.as_deref().unwrap_or(&settings.voice_stt_url);
        let model_value = v.voice_stt_model_draft.as_deref().unwrap_or(&settings.voice_stt_model);
        let url_ph = settings.voice_stt_provider.default_url();
        let model_ph = settings.voice_stt_provider.default_model();
        let model_note = match settings.voice_stt_provider {
            VoiceSttProvider::Qwen => {
                Some("Supports qwen3-asr-flash, qwen-audio-3.1-realtime-flash, etc. Leave blank for default.")
            }
            VoiceSttProvider::Doubao => Some("Supports Doubao Seed multimodal models or Ark endpoint IDs."),
            VoiceSttProvider::Groq => Some("Supports Whisper models on Groq (e.g. whisper-large-v3-turbo)."),
            _ => None,
        };
        let key_note = if settings.voice_stt_provider == VoiceSttProvider::OpenaiCompatible
            || (!url_value.trim().is_empty() && settings.voice_stt_provider == VoiceSttProvider::Default)
        {
            "Optional if CUSTOM_OPENAPI_KEY is saved in API keys; otherwise paste a key here."
        } else {
            match settings.voice_stt_provider {
                VoiceSttProvider::Qwen => "Optional if DASHSCOPE_API_KEY is saved; otherwise paste your DashScope key.",
                VoiceSttProvider::Doubao => {
                    "Optional if ARK_API_KEY is saved; otherwise paste your Volcengine Ark key."
                }
                VoiceSttProvider::Groq => "Optional if GROQ_API_KEY is saved; otherwise paste your Groq key.",
                _ => "Optional. Kept in Windows Credential Manager; leave blank to reuse your main key.",
            }
        };
        section!(f, "Cloud speech-to-text (non-Live)", {
            f.row("Provider", Some(stt_note), Trailing::Controls(provider_ctls));
            f.row(
                "API URL",
                Some("Supports https:// or wss://"),
                Trailing::Controls(vec![Ctl::Field {
                    id: FieldId::VoiceSttUrl,
                    w: 310.0,
                    secret: false,
                    mono: true,
                    placeholder: url_ph,
                    value: url_value,
                }]),
            );
            if let Some(err) = v.voice_stt_url_error.as_deref() {
                f.error_row(err);
            }
            f.row(
                "Allow HTTP (unencrypted)",
                Some("Allow http:// or ws:// for private or LAN speech servers. Leave off to require https:// or wss://."),
                Trailing::Switch(settings.voice_stt_allow_http, Some(Setting::VoiceSttAllowHttp)),
            );
            if settings.voice_stt_provider == VoiceSttProvider::Deepseek {
                f.row(
                    "Model",
                    Some("DeepSeek ASR uses a single built-in model."),
                    Trailing::Text("asr"),
                );
            } else {
                f.row(
                    "Model",
                    model_note,
                    Trailing::Controls(vec![Ctl::Field {
                        id: FieldId::VoiceSttModel,
                        w: 310.0,
                        secret: false,
                        mono: true,
                        placeholder: model_ph,
                        value: model_value,
                    }]),
                );
            }
            if voice_key_saved && !v.voice_key_draft.replacing {
                f.row(
                    "API key",
                    Some("Saved in Credential Manager"),
                    Trailing::Controls(vec![
                        Ctl::Button {
                            text: "Replace",
                            hit: Hit::ReplaceVoiceSttKey,
                            enabled: true,
                        },
                        Ctl::Button {
                            text: "Remove",
                            hit: Hit::RemoveVoiceSttKey,
                            enabled: true,
                        },
                    ]),
                );
            } else {
                let mut key_ctls = vec![
                    Ctl::Field {
                        id: FieldId::VoiceSttKey,
                        w: if voice_key_saved { 142.0 } else { 204.0 },
                        secret: true,
                        mono: false,
                        placeholder: "Paste the key",
                        value: &v.voice_key_draft.value,
                    },
                    Ctl::Button {
                        text: "Save",
                        hit: Hit::SaveVoiceSttKey,
                        enabled: v.voice_key_draft.can_save(),
                    },
                ];
                if voice_key_saved {
                    key_ctls.push(Ctl::Button {
                        text: "Cancel",
                        hit: Hit::CancelVoiceSttKeyReplace,
                        enabled: true,
                    });
                }
                f.row("API key", Some(key_note), Trailing::Controls(key_ctls));
            }
            if v.voice_key_draft.save_failed {
                f.row("Could not save to Credential Manager. Try again.", None, Trailing::None);
            }
        });
    }
    section!(f, "On-device speech models", {
        let local_live_toggle_note = if settings.local_live_voice && !settings.voice_stays_local() {
            "Turn on Voice stays on this PC or click Use on a local model below to activate local Live voice."
        } else {
            "Keep listening hands-free across turns using your on-device speech model (auto-stops after 800 ms pause and resumes after each reply). Audio stays on this PC."
        };
        f.row(
            "Allow local Live voice",
            Some(local_live_toggle_note),
            Trailing::Switch(settings.local_live_voice, Some(Setting::LocalLiveVoice)),
        );
        let wake_note = if settings.wake_word_enabled && !settings.local_live_ready() {
            "Turn on Voice stays on this PC and Allow local Live voice above to activate the wake phrase gate."
        } else {
            "In local Live standby, ignore ambient speech until you say \u{201C}Hey Freefall\u{201D} or \u{201C}你好 Freefall\u{201D} (say \u{201C}Stop Freefall\u{201D} to stop). Zero cloud audio."
        };
        f.row(
            "Offline wake phrase gate",
            Some(wake_note),
            Trailing::Switch(settings.wake_word_enabled, Some(Setting::WakeWordEnabled)),
        );
        for (idx, sm) in LOCAL_SPEECH_MODELS.iter().enumerate() {
            let st = facts.speech.state(sm.id);
            let partial_pct = facts.speech.partial_progress(sm.id);
            let active = settings.speech_model == sm.id;
            let note = match &st {
                SpeechModelState::Downloading(pct) => {
                    format!("{} \u{00B7} Downloading {}%", sm.size, (pct * 100.0).round() as u32)
                }
                SpeechModelState::Importing(pct) => {
                    format!("{} \u{00B7} Importing {}%", sm.size, (pct * 100.0).round() as u32)
                }
                SpeechModelState::Missing if partial_pct.is_some() => {
                    let pct = partial_pct.unwrap_or(0.0);
                    format!(
                        "{} \u{00B7} Paused at {}% (resumable)",
                        sm.size,
                        (pct * 100.0).round() as u32
                    )
                }
                SpeechModelState::NeedsRuntime(msg)
                | SpeechModelState::Unavailable(msg)
                | SpeechModelState::Failed(msg) => {
                    format!("{} \u{00B7} {}", sm.size, msg)
                }
                _ => format!("{} \u{00B7} {}", sm.size, sm.note),
            };
            let trailing = match st {
                SpeechModelState::Ready => {
                    let mut ctls = Vec::new();
                    if active {
                        ctls.push(Ctl::Status {
                            text: "Active",
                            dot: p.landed,
                        });
                    } else {
                        ctls.push(Ctl::Button {
                            text: "Use",
                            hit: Hit::UseSpeechModel(idx),
                            enabled: true,
                        });
                    }
                    if !sm.is_built_in() {
                        ctls.push(Ctl::Button {
                            text: "Remove",
                            hit: Hit::RemoveSpeechModel(idx),
                            enabled: facts.speech.working.is_none() && facts.speech.removing.is_none(),
                        });
                    }
                    Trailing::Controls(ctls)
                }
                SpeechModelState::Downloading(_) | SpeechModelState::Importing(_) => {
                    Trailing::Button("Cancel", Hit::CancelSpeechDownload)
                }
                SpeechModelState::Checking => Trailing::Text("Checking\u{2026}"),
                SpeechModelState::Missing | SpeechModelState::Failed(_) => Trailing::Controls(vec![
                    Ctl::Button {
                        text: if partial_pct.is_some() { "Resume" } else { "Download" },
                        hit: Hit::DownloadSpeechModel(idx),
                        enabled: facts.speech.working.is_none(),
                    },
                    Ctl::Button {
                        text: "Import",
                        hit: Hit::ImportSpeechModel(idx),
                        enabled: facts.speech.working.is_none(),
                    },
                ]),
                SpeechModelState::Unavailable(_) | SpeechModelState::NeedsRuntime(_) => Trailing::Text("Unavailable"),
            };
            f.row(sm.name, Some(&note), trailing);
        }
        let (qwen_note, qwen_trailing) = if facts.speech.qwen_setup_running {
            (
                "Auto-provisioning Python 3.13, PyTorch and qwen-asr in a PowerShell window (China mirrors first, official fallback).",
                Trailing::Controls(vec![Ctl::Status {
                    text: "Setting up\u{2026}",
                    dot: p.hold,
                }]),
            )
        } else if facts.speech.qwen_runtime_ready == Some(true) {
            (
                "Isolated environment in ~/.freefall/qwen-asr-venv (Python 3.13 + PyTorch + qwen-asr).",
                Trailing::Controls(vec![Ctl::Status {
                    text: "Ready",
                    dot: p.landed,
                }]),
            )
        } else if facts.speech.qwen_runtime_ready == Some(false) {
            (
                facts.speech.qwen_setup_error.as_deref().unwrap_or(
                    "Reuses local Python 3.13 or auto-installs via China mirrors first (official fallback), detecting GPU or CPU.",
                ),
                Trailing::Controls(vec![Ctl::Button {
                    text: "Auto setup",
                    hit: Hit::SetupQwenAsrRuntime,
                    enabled: true,
                }]),
            )
        } else {
            (
                "Optional isolated runtime for Qwen3-ASR models (PyTorch + qwen-asr).",
                Trailing::Text("Checking\u{2026}"),
            )
        };
        f.row("Qwen3-ASR runtime", Some(qwen_note), qwen_trailing);
    });
    f.y -= 8.0;
    f.note(
        "Downloads support resume, try Hugging Face first and fall back to a China mirror automatically, with SHA-256 verification.",
    );
    f.y += 12.0;
    if facts.speech.needs_runtime {
        f.y -= 8.0;
        f.note("On-device speech needs the local-stt runtime (onnx-asr, onnxruntime). In a source install, run: uv sync --extra local-stt");
        f.y += 12.0;
    }
    let engine_label = match settings.voice_engine {
        VoiceEngine::System => "On this PC",
        VoiceEngine::OpenAI => "OpenAI (cloud)",
    };
    let voice_label = if settings.voice_name.trim().is_empty() {
        "Default"
    } else {
        settings.voice_name.as_str()
    };
    let rate_idx = if settings.voice_rate < 0.35 {
        0
    } else if settings.voice_rate > 0.65 {
        2
    } else {
        1
    };
    section!(f, "Spoken replies", {
        f.row(
            "Speak replies",
            Some("Off by default. Answers are always written on screen; this reads them out loud too."),
            Trailing::Switch(settings.voice_on, Some(Setting::VoiceOn)),
        );
        let engine_note = if settings.voice_engine == VoiceEngine::OpenAI && !(facts.key_saved)("OPENAI_API_KEY") {
            Some("Needs OPENAI_API_KEY in Settings > Models > API keys (falls back to this PC's voice until saved).")
        } else {
            None
        };
        f.row(
            "Voice engine",
            engine_note,
            Trailing::Controls(vec![Ctl::Popup {
                text: engine_label,
                w: 150.0,
                mono: false,
                hit: Hit::PickVoiceEngine,
            }]),
        );
        f.row(
            "Voice",
            None,
            Trailing::Controls(vec![Ctl::Popup {
                text: voice_label,
                w: 180.0,
                mono: false,
                hit: Hit::PickVoiceName,
            }]),
        );
        f.row(
            "Rate",
            None,
            Trailing::Controls(vec![Ctl::Segment {
                items: vec![
                    ("Slow", rate_idx == 0, Hit::VoiceRate(0)),
                    ("Normal", rate_idx == 1, Hit::VoiceRate(1)),
                    ("Fast", rate_idx == 2, Hit::VoiceRate(2)),
                ],
                w: 200.0,
            }]),
        );
        f.row(
            "Test",
            Some("Speaks one sample line in the chosen voice. No microphone needed."),
            Trailing::Button("Play a test reply", Hit::TestVoice),
        );
    });
    section!(f, "Custom vocabulary", {
        let can_add_vocab = !v.vocab_spoken.trim().is_empty() && !v.vocab_target.trim().is_empty();
        f.row(
            "Accent rule",
            Some("Fixes recurring speech mishearings (saved in custom_vocab.json)."),
            Trailing::Controls(vec![
                Ctl::Field {
                    id: FieldId::VocabSpoken,
                    w: 112.0,
                    secret: false,
                    mono: false,
                    placeholder: "Heard as",
                    value: &v.vocab_spoken,
                },
                Ctl::Field {
                    id: FieldId::VocabTarget,
                    w: 112.0,
                    secret: false,
                    mono: false,
                    placeholder: "Target text",
                    value: &v.vocab_target,
                },
                Ctl::Button {
                    text: "Add",
                    hit: Hit::AddVocab,
                    enabled: can_add_vocab,
                },
            ]),
        );
        if let Some(err) = facts.vocab_error {
            f.error_row(err);
        }
        if facts.vocab_entries.is_empty() {
            f.row(
                "No custom vocabulary rules yet",
                Some("Built-in accent rules are active automatically. Add your own above."),
                Trailing::None,
            );
        } else {
            for (idx, (spoken, target)) in facts.vocab_entries.iter().enumerate() {
                let pair = format!("{spoken} \u{2192} {target}");
                f.row(&pair, None, Trailing::Button("Remove", Hit::RemoveVocab(idx)));
            }
        }
    });
}
