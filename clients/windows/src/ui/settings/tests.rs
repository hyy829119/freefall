#[cfg(test)]
use super::super::draw::Estimate;
use super::*;
use crate::ui::brain::{self, LOCAL_SPEECH_MODELS};
use crate::ui::store::VoiceSttProvider;
use crate::ui::theme::ThemeMode;

fn facts() -> Facts<'static> {
    static CG: ChatGptSignIn = ChatGptSignIn::Unchecked;
    static SP: std::sync::OnceLock<SpeechInstall> = std::sync::OnceLock::new();
    static GR: std::sync::OnceLock<GroundingInstall> = std::sync::OnceLock::new();
    static MEM: std::sync::OnceLock<MemoryContents> = std::sync::OnceLock::new();
    static AN: std::sync::OnceLock<app_notes::Answer> = std::sync::OnceLock::new();
    static MT: MicTestState = MicTestState::Idle;
    static VC: [(String, String); 0] = [];
    Facts {
        open_at_sign_in: false,
        data_dir: "%APPDATA%\\Freefall",
        version: "Version 0.2.0",
        brain_note: None,
        chatgpt: &CG,
        speech: SP.get_or_init(SpeechInstall::new),
        grounding: GR.get_or_init(GroundingInstall::new),
        memory: MEM.get_or_init(MemoryContents::default),
        app_notes: AN.get_or_init(app_notes::Answer::default),
        app_notes_error: None,
        update_status: None,
        shortcut_note: None,
        mic_test: &MT,
        vocab_entries: &VC,
        vocab_error: None,
        doctor_summary: None,
        diagnostics_note: None,
        local_actions_count: 0,
        key_saved: &|a| a == "OPENAI_API_KEY",
    }
}

#[test]
fn every_tab_lays_out() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    for (tab, name) in TABS.iter().enumerate() {
        let v = View { tab, ..View::default() };
        let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::light(), &Estimate);
        assert!(s.texts().contains(name));
        assert_eq!(
            s.hits.iter().filter(|(_, h)| matches!(h, Hit::Tab(_))).count(),
            TABS.len()
        );
    }
}

#[test]
fn switches_and_buttons_are_clickable() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let s = layout(
        &Settings::default(),
        &m,
        &facts(),
        &View::default(),
        &Palette::dark(),
        &Estimate,
    );
    let r = s
        .hits
        .iter()
        .find(|(_, h)| *h == Hit::Toggle(Setting::Companion))
        .unwrap()
        .0;
    assert_eq!(
        s.hit(r.right() - 10.0, r.mid_y()),
        Some(Hit::Toggle(Setting::Companion))
    );
    // Safety tab now exposes DriveConsent and ConfirmRisky switches!
    let v = View {
        tab: 3,
        ..View::default()
    };
    let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::dark(), &Estimate);
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::DriveConsent)));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::ConfirmRisky)));
}

#[test]
fn models_pick_a_provider_and_keep_keys() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let mut v = View {
        tab: 2,
        ..View::default()
    };
    let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::light(), &Estimate);
    let t = s.texts();
    assert!(t.contains(&"OpenAI"), "the provider popup");
    assert!(t.contains(&"OPENROUTER_API_KEY"), "the first key account");
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::PickProvider));
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::BrainUrl && i.value.starts_with("ws://"))
    );
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::Model && i.value == "gpt-6-luna")
    );
    assert!(s.inputs.iter().any(|i| i.id == FieldId::Key && i.secret));
    assert!(!s.hits.iter().any(|(_, h)| *h == Hit::SaveKey), "nothing typed yet");
    v.key_account = brain::key_accounts()
        .iter()
        .position(|a| *a == "OPENAI_API_KEY")
        .unwrap();
    let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::light(), &Estimate);
    assert!(s.texts().contains(&"Saved in Credential Manager"));
    assert!(s.inputs.iter().all(|i| i.id != FieldId::Key));
}

#[test]
fn voice_tab_exposes_independent_cloud_speech_api() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let v_top = View {
        tab: 1,
        scroll: 0.0,
        ..View::default()
    };
    let v = View {
        tab: 1,
        scroll: 560.0,
        ..View::default()
    };
    let settings = Settings {
        voice_stt_provider: VoiceSttProvider::OpenaiCompatible,
        voice_stt_url: "https://api.siliconflow.cn/v1".into(),
        voice_stt_model: "FunAudioLLM/SenseVoiceSmall".into(),
        ..Settings::default()
    };
    let s_top = layout(&settings, &m, &facts(), &v_top, &Palette::light(), &Estimate);
    assert!(s_top.hits.iter().any(|(_, h)| *h == Hit::PickLiveProvider));

    let s = layout(&settings, &m, &facts(), &v, &Palette::light(), &Estimate);
    assert!(s.texts().contains(&"Cloud speech-to-text (non-Live)"));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::PickVoiceSttProvider));
    assert!(
        s.hits
            .iter()
            .any(|(_, h)| *h == Hit::Toggle(Setting::VoiceSttAllowHttp))
    );
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::ResetVoiceStt));
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::VoiceSttUrl && i.value == "https://api.siliconflow.cn/v1")
    );
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::VoiceSttModel && i.value == "FunAudioLLM/SenseVoiceSmall")
    );
    assert!(s.inputs.iter().any(|i| i.id == FieldId::VoiceSttKey && i.secret));

    // When the independent voice key is saved, Replace and Remove buttons appear instead of the secret field.
    let mut f_saved = facts();
    f_saved.key_saved = &|a| a == brain::VOICE_STT_KEY_ACCOUNT;
    let s2 = layout(&settings, &m, &f_saved, &v, &Palette::light(), &Estimate);
    assert!(s2.hits.iter().any(|(_, h)| *h == Hit::ReplaceVoiceSttKey));
    assert!(s2.hits.iter().any(|(_, h)| *h == Hit::RemoveVoiceSttKey));
    assert!(s2.inputs.iter().all(|i| i.id != FieldId::VoiceSttKey));

    // Replacing a saved voice key shows Cancel + Save + secret field, and preserves scroll drafts & error.
    let mut v_rep = v.clone();
    v_rep.scroll = 620.0;
    v_rep.voice_key_draft.begin_replacement();
    v_rep.voice_key_draft.value = "sk-new".into();
    v_rep.voice_stt_url_draft = Some("http://bad-remote.example/v1".into());
    v_rep.voice_stt_url_error = Some(brain::STT_URL_TLS_RULE.into());
    let s3 = layout(&settings, &m, &f_saved, &v_rep, &Palette::light(), &Estimate);
    assert!(s3.hits.iter().any(|(_, h)| *h == Hit::CancelVoiceSttKeyReplace));
    assert!(s3.hits.iter().any(|(_, h)| *h == Hit::SaveVoiceSttKey));
    assert!(
        s3.inputs
            .iter()
            .any(|i| i.id == FieldId::VoiceSttUrl && i.value == "http://bad-remote.example/v1")
    );
    assert!(
        s3.inputs
            .iter()
            .any(|i| i.id == FieldId::VoiceSttKey && i.secret && i.value == "sk-new")
    );
    assert!(s3.texts().contains(&brain::STT_URL_TLS_RULE));

    // DeepSeek protocol uses its single built-in `asr` model without a Model edit control.
    let ds_settings = Settings {
        voice_stt_provider: VoiceSttProvider::Deepseek,
        ..Settings::default()
    };
    let s4 = layout(&ds_settings, &m, &facts(), &v, &Palette::light(), &Estimate);
    assert!(s4.inputs.iter().all(|i| i.id != FieldId::VoiceSttModel));
    assert!(s4.texts().contains(&"asr"));

    // Even with saved defaults, an uncommitted/invalid URL draft surfaces the Reset button.
    let v_err = View {
        tab: 1,
        scroll: 400.0,
        voice_stt_url_draft: Some("http://bad".into()),
        voice_stt_url_error: Some(brain::STT_URL_TLS_RULE.into()),
        ..View::default()
    };
    let s5 = layout(&Settings::default(), &m, &facts(), &v_err, &Palette::light(), &Estimate);
    assert!(s5.hits.iter().any(|(_, h)| *h == Hit::ResetVoiceStt));
}

#[test]
fn voice_tab_offers_download_and_import_for_on_device_models() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let v = View {
        tab: 1,
        scroll: 880.0,
        ..View::default()
    };
    let mut speech = SpeechInstall::new();
    speech.feed_status("parakeet:v3 missing");
    speech.feed_status("whisper:small missing");
    let mut f = facts();
    f.speech = &speech;
    let s = layout(&Settings::default(), &m, &f, &v, &Palette::light(), &Estimate);
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::DownloadSpeechModel(0)));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::ImportSpeechModel(0)));
    assert!(s.texts().contains(&"Download"));
    assert!(s.texts().contains(&"Import"));

    // While importing one model, Cancel appears and other models' Download/Import buttons disable.
    speech.begin_import("parakeet:v3");
    speech.feed_install("progress 0.50");
    let mut f2 = facts();
    f2.speech = &speech;
    let s2 = layout(&Settings::default(), &m, &f2, &v, &Palette::light(), &Estimate);
    assert!(s2.hits.iter().any(|(_, h)| *h == Hit::CancelSpeechDownload));
    assert!(s2.texts().iter().any(|t| t.contains("Importing 50%")));
    assert!(!s2.hits.iter().any(|(_, h)| *h == Hit::DownloadSpeechModel(2)));
    assert!(!s2.hits.iter().any(|(_, h)| *h == Hit::ImportSpeechModel(2)));

    // Built-in Windows Speech (zh-CN) offers Use without Download/Import/Remove.
    let win_idx = LOCAL_SPEECH_MODELS
        .iter()
        .position(|m| m.id == "windows:zh-CN")
        .expect("windows:zh-CN in LOCAL_SPEECH_MODELS");
    let v_win = View {
        tab: 1,
        scroll: (s2.content_height - HEIGHT - 440.0).max(0.0),
        ..View::default()
    };
    let s3 = layout(&Settings::default(), &m, &f2, &v_win, &Palette::light(), &Estimate);
    assert!(s3.hits.iter().any(|(_, h)| *h == Hit::UseSpeechModel(win_idx)));
    assert!(!s3.hits.iter().any(|(_, h)| *h == Hit::DownloadSpeechModel(win_idx)));
    assert!(!s3.hits.iter().any(|(_, h)| *h == Hit::RemoveSpeechModel(win_idx)));
    assert!(s3.texts().iter().any(|t| t.contains("China mirror")));

    // Qwen3-ASR runtime row exposes Auto setup when missing and Ready once installed.
    speech.feed_status("qwen-asr-runtime missing");
    let mut f3 = facts();
    f3.speech = &speech;
    let s4 = layout(&Settings::default(), &m, &f3, &v_win, &Palette::light(), &Estimate);
    assert!(s4.hits.iter().any(|(_, h)| *h == Hit::SetupQwenAsrRuntime));
    assert!(s4.texts().contains(&"Auto setup"));

    speech.feed_status("qwen-asr-runtime ready");
    let mut f4 = facts();
    f4.speech = &speech;
    let s5 = layout(&Settings::default(), &m, &f4, &v_win, &Palette::light(), &Estimate);
    assert!(!s5.hits.iter().any(|(_, h)| *h == Hit::SetupQwenAsrRuntime));
    assert!(s5.texts().contains(&"Ready"));
}

#[test]
fn models_tab_exposes_custom_private_model_section() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let custom_key_idx = brain::key_accounts()
        .iter()
        .position(|a| *a == brain::CUSTOM_MODEL_KEY_ACCOUNT)
        .expect("CUSTOM_OPENAPI_KEY must be in key_accounts");
    let v = View {
        tab: 2,
        scroll: 220.0,
        key_account: custom_key_idx,
        ..View::default()
    };
    let settings = Settings {
        provider: brain::CUSTOM_PROVIDER.into(),
        model: "private-qwen-27b".into(),
        custom_model_url: "http://10.0.0.5:8080".into(),
        custom_model_alias: "Lab Qwen".into(),
        custom_model_name: "private-qwen-27b".into(),
        custom_allow_http: true,
        ..Settings::default()
    };
    let s = layout(&settings, &m, &facts(), &v, &Palette::light(), &Estimate);
    let t = s.texts();
    assert!(t.contains(&"Custom private model"));
    assert!(t.contains(&"API URL"));
    assert!(t.contains(&"Model alias"));
    assert!(t.contains(&"Model name"));
    assert!(t.contains(&"Allow HTTP (unencrypted)"));
    // Unified under API keys (CUSTOM_OPENAPI_KEY) — no duplicate Password/API key row inside Custom section.
    assert!(!t.contains(&"Password / API key"));
    assert!(t.contains(&"CUSTOM_OPENAPI_KEY"));
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::CustomModelUrl && i.value == "http://10.0.0.5:8080")
    );
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::CustomModelAlias && i.value == "Lab Qwen")
    );
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::Model && i.value == "private-qwen-27b")
    );
    assert!(s.inputs.iter().any(|i| i.id == FieldId::Key && i.secret));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::CustomAllowHttp)));

    // When CUSTOM_OPENAPI_KEY is saved, API keys shows Replace and Remove buttons instead of the secret field.
    let mut f_saved = facts();
    f_saved.key_saved = &|a| a == brain::CUSTOM_MODEL_KEY_ACCOUNT;
    let s2 = layout(&settings, &m, &f_saved, &v, &Palette::light(), &Estimate);
    assert!(s2.hits.iter().any(|(_, h)| *h == Hit::ReplaceKey));
    assert!(s2.hits.iter().any(|(_, h)| *h == Hit::RemoveKey));
    assert!(s2.inputs.iter().all(|i| i.id != FieldId::Key));

    // Replacing in API keys preserves typed/pasted draft value in FieldId::Key (never wiped back to "")
    // and exposes Save + Cancel, alongside any Custom URL inline error.
    let mut v_rep = View {
        tab: 2,
        scroll: 260.0,
        key_account: custom_key_idx,
        ..View::default()
    };
    v_rep.draft.begin_replacement();
    v_rep.draft.value = "sk-custom-test".into();
    v_rep.custom_url_draft = Some("http://10.0.0.5:8080".into());
    v_rep.custom_url_error = Some(brain::CUSTOM_URL_TLS_RULE.into());
    let s3 = layout(&settings, &m, &f_saved, &v_rep, &Palette::light(), &Estimate);
    assert!(s3.hits.iter().any(|(_, h)| *h == Hit::CancelKeyReplace));
    assert!(s3.hits.iter().any(|(_, h)| *h == Hit::SaveKey));
    assert!(
        s3.inputs
            .iter()
            .any(|i| i.id == FieldId::Key && i.secret && i.value == "sk-custom-test")
    );
    assert!(s3.texts().contains(&brain::CUSTOM_URL_TLS_RULE));

    // Long aliases truncate cleanly in the compact Provider and model status pill.
    let long_alias = Settings {
        custom_model_alias: "Very Long Private Enterprise Model Alias".into(),
        ..settings
    };
    let s4 = layout(
        &long_alias,
        &m,
        &facts(),
        &View {
            tab: 2,
            scroll: 0.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(s4.texts().contains(&"Very Long Pri\u{2026}"));
}

#[test]
fn voice_and_custom_url_inputs_stay_inside_card_bounds() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let card_left = SIDEBAR + 24.0 + 12.0;
    let card_right = WIDTH - 24.0 - 12.0;

    let voice_settings = Settings {
        voice_stt_provider: VoiceSttProvider::Qwen,
        voice_stt_url: "wss://ws-demo.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime".into(),
        voice_stt_model: "qwen-audio-3.1-realtime-flash".into(),
        ..Settings::default()
    };
    let sv = layout(
        &voice_settings,
        &m,
        &facts(),
        &View {
            tab: 1,
            scroll: 450.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    let url_input = sv
        .inputs
        .iter()
        .find(|i| i.id == FieldId::VoiceSttUrl)
        .expect("VoiceSttUrl input present");
    assert!(url_input.rect.x >= card_left, "left bound: {:?}", url_input.rect);
    assert!(
        url_input.rect.right() <= card_right + 0.5,
        "right bound: {:?}",
        url_input.rect
    );
    assert!(url_input.rect.w >= 300.0, "wide enough for URLs: {:?}", url_input.rect);
    assert!(sv.texts().contains(&"Supports https:// or wss://"));

    for inp in &sv.inputs {
        assert!(inp.rect.x >= card_left - 0.5 && inp.rect.right() <= card_right + 0.5);
    }

    // Selecting an on-device speech_model reflects as ON in the "Voice stays on this PC" switch,
    // collapses paused cloud Live & Cloud STT inputs, and preserves Reset when custom cloud STT exists.
    let local_model_settings = Settings {
        voice_local: false,
        speech_model: "whisper:small".into(),
        local_live_voice: true,
        live_provider: brain::CUSTOM_LIVE_SENTINEL.into(),
        live_url: "ws://127.0.0.1:8091/v1/realtime".into(),
        live_model: "openbmb/MiniCPM-o-4_5".into(),
        voice_stt_provider: VoiceSttProvider::OpenaiCompatible,
        voice_stt_url: "https://api.siliconflow.cn/v1".into(),
        ..Settings::default()
    };
    assert!(local_model_settings.voice_stays_local());
    let sl_top = layout(
        &local_model_settings,
        &m,
        &facts(),
        &View {
            tab: 1,
            scroll: 0.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(sl_top.texts().contains(&"On-device live"));
    assert!(
        sl_top
            .texts()
            .contains(&"Using Whisper Small for hands-free Live voice (audio stays on this PC).")
    );
    assert!(sl_top.hits.iter().all(|(_, h)| *h != Hit::PickLiveProvider));
    assert!(sl_top.inputs.iter().all(|i| i.id != FieldId::LiveUrl));
    assert!(sl_top.inputs.iter().all(|i| i.id != FieldId::LiveModel));
    let sl = layout(
        &local_model_settings,
        &m,
        &facts(),
        &View {
            tab: 1,
            scroll: 320.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(sl.texts().contains(&"Paused while Voice stays on this PC is on."));
    assert!(sl.hits.iter().any(|(_, h)| *h == Hit::ResetVoiceStt));
    assert!(sl.inputs.iter().all(|i| i.id != FieldId::VoiceSttUrl));
    assert!(sl.inputs.iter().all(|i| i.id != FieldId::VoiceSttModel));
    assert!(sl.inputs.iter().all(|i| i.id != FieldId::VoiceSttKey));

    // While Live or listening is active, Test mic is disabled with an actionable explanation.
    let mut m_live = Model::new("Ctrl+Space", true, Vec::new());
    m_live.live = true;
    let sl_live = layout(
        &local_model_settings,
        &m_live,
        &facts(),
        &View {
            tab: 1,
            scroll: 0.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(
        sl_live
            .texts()
            .contains(&"Stop Live or voice capture before running a microphone test.")
    );
    assert!(sl_live.hits.iter().all(|(_, h)| *h != Hit::MicTestToggle));

    // Enabling Allow local Live voice while Voice stays on this PC is off tells the user how to activate it.
    let inactive_local_live = Settings {
        local_live_voice: true,
        ..Settings::default()
    };
    let mut saw_hint = false;
    let mut y = 0.0f32;
    let probe = layout(
        &inactive_local_live,
        &m,
        &facts(),
        &View {
            tab: 1,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    while y <= probe.content_height {
        let s = layout(
            &inactive_local_live,
            &m,
            &facts(),
            &View {
                tab: 1,
                scroll: y,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        if s.texts().contains(
            &"Turn on Voice stays on this PC or click Use on a local model below to activate local Live voice.",
        ) {
            saw_hint = true;
            break;
        }
        y += HEIGHT * 0.5;
    }
    assert!(saw_hint);
}

#[test]
fn smooth_pointer_and_interrupt_on_input_toggles_appear_in_general_and_safety() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let st = Settings::default();
    assert!(st.smooth_pointer);
    assert!(st.interrupt_on_input);

    let general = layout(
        &st,
        &m,
        &facts(),
        &View {
            tab: 0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(
        general
            .hits
            .iter()
            .any(|(_, h)| *h == Hit::Toggle(Setting::SmoothPointer))
    );
    assert!(general.texts().contains(&"Smooth pointer movement"));

    let safety = layout(
        &st,
        &m,
        &facts(),
        &View {
            tab: 3,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(
        safety
            .hits
            .iter()
            .any(|(_, h)| *h == Hit::Toggle(Setting::InterruptOnInput))
    );
    assert!(safety.texts().contains(&"Let my input interrupt a running task"));
}

#[test]
fn general_tab_exposes_three_theme_modes_and_adapts_text_colors() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let light_settings = Settings {
        theme: ThemeMode::Light,
        ..Settings::default()
    };
    let light_p = Palette::for_theme(light_settings.theme, super::super::theme::Appearance::Dark);
    let s_light = layout(&light_settings, &m, &facts(), &View::default(), &light_p, &Estimate);
    assert!(s_light.texts().contains(&"Theme mode"));
    for tm in ThemeMode::ALL {
        assert!(s_light.texts().contains(&tm.title()));
        assert!(s_light.hits.iter().any(|(_, h)| *h == Hit::ThemeMode(tm)));
    }
    let title_color = |sc: &Scene, needle: &str| {
        sc.ops.iter().find_map(|op| match op {
            Op::Text { text, color, .. } if text == needle => Some(*color),
            _ => None,
        })
    };
    assert_eq!(title_color(&s_light, "Theme mode"), Some(light_p.ink));
    assert_eq!(title_color(&s_light, "Light"), Some(light_p.ink));
    assert_eq!(title_color(&s_light, "Dark"), Some(light_p.ink2));

    let dark_settings = Settings {
        theme: ThemeMode::Dark,
        ..Settings::default()
    };
    let dark_p = Palette::for_theme(dark_settings.theme, super::super::theme::Appearance::Light);
    let s_dark = layout(&dark_settings, &m, &facts(), &View::default(), &dark_p, &Estimate);
    assert_eq!(title_color(&s_dark, "Theme mode"), Some(dark_p.ink));
    assert_eq!(title_color(&s_dark, "Dark"), Some(dark_p.ink));
    assert_eq!(title_color(&s_dark, "Light"), Some(dark_p.ink2));
    assert_ne!(light_p.ink, dark_p.ink);
    assert_ne!(light_p.surface, dark_p.surface);

    // All three theme buttons are visible without scrolling and non-overlapping.
    let mut rects = Vec::new();
    for tm in ThemeMode::ALL {
        let r = s_light
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::ThemeMode(tm))
            .expect("theme mode hit visible")
            .0;
        assert!(r.y >= 44.0 && r.bottom() <= HEIGHT, "hit outside viewport: {r:?}");
        assert_eq!(s_light.hit(r.mid_x(), r.mid_y()), Some(Hit::ThemeMode(tm)));
        rects.push(r);
    }
    assert!(rects[0].right() <= rects[1].x && rects[1].right() <= rects[2].x);

    // Chinese localization covers the section, label, note, and all three options.
    use super::super::i18n::{Lang, translate};
    assert_eq!(translate(Lang::Zh, "Appearance"), "外观");
    assert_eq!(translate(Lang::Zh, "Theme mode"), "主题模式");
    assert_eq!(translate(Lang::Zh, "Light"), "纯白模式");
    assert_eq!(translate(Lang::Zh, "Dark"), "暗黑模式");
    assert_eq!(translate(Lang::Zh, "Follow system"), "跟随系统");
}

#[test]
fn voice_tab_shows_resume_button_and_paused_percentage_for_partial_models() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let st = Settings::default();
    let mut speech = SpeechInstall::new();
    speech.feed_status("qwen3-asr:0.6b missing");
    speech.feed_status("partial qwen3-asr:0.6b 0.43");
    speech.feed_status("qwen-asr-runtime missing");
    let f = Facts {
        speech: &speech,
        ..facts()
    };
    let scene = layout(
        &st,
        &m,
        &f,
        &View {
            tab: 1,
            scroll: 400.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    let texts = scene.texts();
    assert!(texts.contains(&"Resume"), "missing Resume button: {texts:?}");
    assert!(
        texts.iter().any(|t| t.contains("Paused at 43% (resumable)")),
        "missing paused percentage note: {texts:?}"
    );

    // Even when the brain Python is unsupported for ONNX (e.g. 3.14 -> `unavailable`),
    // Auto setup for Qwen3-ASR stays clickable so users never have to install Python 3.13 manually.
    let mut speech_314 = SpeechInstall::new();
    speech_314.feed_status("unavailable");
    speech_314.feed_status("qwen3-asr:0.6b missing");
    speech_314.feed_status("qwen-asr-runtime missing");
    let f_314 = Facts {
        speech: &speech_314,
        ..facts()
    };
    let mut found_auto_setup = false;
    for scroll in [500.0_f32, 750.0, 1050.0, 1300.0, 1550.0] {
        let scene_314 = layout(
            &st,
            &m,
            &f_314,
            &View {
                tab: 1,
                scroll,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        if scene_314.hits.iter().any(|(_, h)| *h == Hit::SetupQwenAsrRuntime)
            && scene_314.texts().contains(&"Auto setup")
        {
            found_auto_setup = true;
            break;
        }
    }
    assert!(
        found_auto_setup,
        "Auto setup hit missing under unavailable brain Python"
    );
}

#[test]
fn general_voice_and_models_tabs_expose_new_tools_aec_mictest_vocab_and_reasoning() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let st = Settings::default();

    // Tab 0 (General): Local tools (File search tool + Screen text assist OCR).
    let mut found_file_search = false;
    let mut found_ocr = false;
    for scroll in [200.0_f32, 350.0, 500.0, 650.0, 800.0] {
        let s = layout(
            &st,
            &m,
            &facts(),
            &View {
                tab: 0,
                scroll,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        found_file_search |= s.hits.iter().any(|(_, h)| *h == Hit::PickFileSearch);
        found_ocr |= s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::OcrAssist));
    }
    assert!(found_file_search, "missing File search tool popup in General tab");
    assert!(found_ocr, "missing OCR assist switch in General tab");

    // Tab 1 (Voice): AEC switch, Mic test + Use in vocab, and Custom vocabulary add/remove.
    let heard = MicTestState::Heard {
        text: "打开鹅捷浏览器".into(),
        ms: 128,
    };
    let entries = vec![("鹅捷浏览器".to_string(), "Edge浏览器".to_string())];
    let mut f = facts();
    f.mic_test = &heard;
    f.vocab_entries = &entries;

    let sv_top = layout(
        &st,
        &m,
        &f,
        &View {
            tab: 1,
            scroll: 0.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(sv_top.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::EchoCancel)));
    assert!(sv_top.hits.iter().any(|(_, h)| *h == Hit::MicTestToggle));
    assert!(sv_top.hits.iter().any(|(_, h)| *h == Hit::MicTestUseVocab));
    assert!(sv_top.texts().iter().any(|t| t.contains("128 ms")));

    let sv_bot = layout(
        &st,
        &m,
        &f,
        &View {
            tab: 1,
            scroll: (sv_top.content_height - HEIGHT).max(0.0),
            vocab_spoken: "比利比利".into(),
            vocab_target: "bilibili".into(),
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(sv_bot.texts().contains(&"Custom vocabulary"));
    assert!(sv_bot.hits.iter().any(|(_, h)| *h == Hit::AddVocab));
    assert!(sv_bot.hits.iter().any(|(_, h)| *h == Hit::RemoveVocab(0)));

    // Tab 2 (Models): Reasoning effort popup + Adaptive reasoning switch + optional visual grounding models.
    let sm_top = layout(
        &st,
        &m,
        &facts(),
        &View {
            tab: 2,
            scroll: 0.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    let mut models_hits = Vec::new();
    let mut my = 0.0_f32;
    while my <= sm_top.content_height {
        let s = layout(
            &st,
            &m,
            &facts(),
            &View {
                tab: 2,
                scroll: my,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        models_hits.extend(s.hits.into_iter().map(|(_, h)| h));
        my += HEIGHT * 0.5;
    }
    assert!(models_hits.contains(&Hit::PickReasoningEffort));
    assert!(models_hits.contains(&Hit::Toggle(Setting::AdaptiveReasoning)));
    assert!(models_hits.contains(&Hit::Toggle(Setting::GroundingRefine)));

    // Tab 1 (Voice -> On-device speech models): Allow local Live voice switch (default off).
    let mut found_local_live = false;
    let mut y = 0.0f32;
    while y <= sv_top.content_height {
        let s = layout(
            &st,
            &m,
            &f,
            &View {
                tab: 1,
                scroll: y,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        if s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::LocalLiveVoice))
            && s.texts().contains(&"Allow local Live voice")
        {
            found_local_live = true;
            break;
        }
        y += HEIGHT * 0.5;
    }
    assert!(found_local_live, "expected Allow local Live voice toggle in Voice tab");
}

#[test]
fn custom_live_realtime_fields_appear_only_when_selected() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let f = facts();

    // Default Gemini Live hides Custom Live inputs.
    let def = Settings::default();
    let s_def = layout(
        &def,
        &m,
        &f,
        &View {
            tab: 1,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(s_def.inputs.iter().all(|i| i.id != FieldId::LiveUrl));
    assert!(s_def.inputs.iter().all(|i| i.id != FieldId::LiveModel));
    assert!(s_def.inputs.iter().all(|i| i.id != FieldId::LiveKey));

    // Selecting Custom (OpenAI Realtime) reveals LiveUrl, LiveAllowHttp, LiveModel, LiveKey, and ResetLiveCustom.
    let custom = Settings {
        live_provider: brain::CUSTOM_LIVE_SENTINEL.into(),
        live_url: "ws://127.0.0.1:8091/v1/realtime?duplex=1".into(),
        live_model: "openbmb/MiniCPM-o-4_5".into(),
        ..Settings::default()
    };
    let s_custom = layout(
        &custom,
        &m,
        &f,
        &View {
            tab: 1,
            live_url_error: Some(brain::LIVE_URL_TLS_RULE.into()),
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(s_custom.hits.iter().any(|(_, h)| *h == Hit::ResetLiveCustom));
    assert!(
        s_custom
            .hits
            .iter()
            .any(|(_, h)| *h == Hit::Toggle(Setting::LiveAllowHttp))
    );
    assert!(s_custom.inputs.iter().any(|i| i.id == FieldId::LiveUrl));
    assert!(s_custom.texts().contains(&brain::LIVE_URL_TLS_RULE));

    let s_custom_low = layout(
        &custom,
        &m,
        &f,
        &View {
            tab: 1,
            scroll: 220.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(s_custom_low.inputs.iter().any(|i| i.id == FieldId::LiveModel));
    assert!(s_custom_low.inputs.iter().any(|i| i.id == FieldId::LiveKey && i.secret));

    // Saved Live API key collapses input to Replace / Remove buttons.
    let f_saved = Facts {
        key_saved: &|acc| acc == brain::LIVE_API_KEY_ACCOUNT,
        ..f
    };
    let s_saved = layout(
        &custom,
        &m,
        &f_saved,
        &View {
            tab: 1,
            scroll: 220.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(s_saved.hits.iter().any(|(_, h)| *h == Hit::ReplaceLiveKey));
    assert!(s_saved.hits.iter().any(|(_, h)| *h == Hit::RemoveLiveKey));
    assert!(s_saved.inputs.iter().all(|i| i.id != FieldId::LiveKey));
}

#[test]
fn tier1_and_tier2_settings_controls_render_and_hit_test() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let st = Settings::default();
    let f = facts();

    // Tab 0 (General): ActionFeedback, PickCaptureDisplay, AddStarterActions, OpenLocalActions, AutoReconnectBrain.
    let mut general_hits = Vec::new();
    for scroll in [0.0_f32, 300.0, 600.0, 900.0, 1200.0] {
        let s = layout(
            &st,
            &m,
            &f,
            &View {
                tab: 0,
                scroll,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        general_hits.extend(s.hits.into_iter().map(|(_, h)| h));
    }
    assert!(general_hits.contains(&Hit::Toggle(Setting::TopBar)));
    assert!(general_hits.contains(&Hit::Toggle(Setting::ActionFeedback)));
    assert!(general_hits.contains(&Hit::PickCaptureDisplay));
    assert!(general_hits.contains(&Hit::AddStarterActions));
    assert!(general_hits.contains(&Hit::OpenLocalActions));
    assert!(general_hits.contains(&Hit::Toggle(Setting::AutoReconnectBrain)));

    // Tab 1 (Voice): ShareSystemAudio, WakeWordEnabled.
    let mut voice_hits = Vec::new();
    for scroll in [0.0_f32, 300.0, 600.0, 900.0] {
        let s = layout(
            &st,
            &m,
            &f,
            &View {
                tab: 1,
                scroll,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        voice_hits.extend(s.hits.into_iter().map(|(_, h)| h));
    }
    assert!(voice_hits.contains(&Hit::Toggle(Setting::ShareSystemAudio)));
    assert!(voice_hits.contains(&Hit::Toggle(Setting::WakeWordEnabled)));

    // Tab 6 (About): RunDoctor, ExportDiagnostics.
    let s_about = layout(
        &st,
        &m,
        &f,
        &View {
            tab: 6,
            scroll: 0.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(s_about.hits.iter().any(|(_, h)| *h == Hit::RunDoctor));
    assert!(s_about.hits.iter().any(|(_, h)| *h == Hit::ExportDiagnostics));
}

#[test]
fn models_tab_exposes_optional_visual_grounding_models_and_controls() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let mut g = GroundingInstall::new();
    g.feed_status("holo3.1:4b ready");
    g.feed_status("ui-tars:1.5-7b missing");
    g.feed_status("partial ui-tars:1.5-7b 0.42");
    g.feed_status("openskydive:9b missing");
    g.feed_status("llama-runtime missing");
    g.finish_refresh(true);
    let f = Facts {
        grounding: &g,
        ..facts()
    };

    // Default: grounding_model is empty ("Off (planner only)"), no Turn off button.
    let def = Settings::default();
    assert!(def.grounding_model.is_empty());
    assert!(!def.grounding_refine);
    let probe = layout(
        &def,
        &m,
        &f,
        &View {
            tab: 2,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    let mut all_hits = Vec::new();
    let mut all_texts = Vec::new();
    let mut y = 0.0_f32;
    while y <= probe.content_height {
        let s = layout(
            &def,
            &m,
            &f,
            &View {
                tab: 2,
                scroll: y,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        all_hits.extend(s.hits.iter().map(|(_, h)| *h));
        all_texts.extend(s.texts().into_iter().map(str::to_string));
        y += HEIGHT * 0.5;
    }
    assert!(all_texts.iter().any(|t| t == "Visual grounding model (optional)"));
    assert!(all_texts.iter().any(|t| t == "Off (planner only)"));
    assert!(all_hits.contains(&Hit::SetupLlamaRuntime));
    assert!(all_hits.contains(&Hit::UseGroundingModel(0)));
    assert!(all_hits.contains(&Hit::RemoveGroundingModel(0)));
    assert!(all_hits.contains(&Hit::DownloadGroundingModel(1)));
    assert!(all_hits.contains(&Hit::ImportGroundingModel(1)));
    assert!(all_hits.contains(&Hit::DownloadGroundingModel(2)));
    assert!(!all_hits.contains(&Hit::DisableGroundingModel));
    assert!(all_texts.iter().any(|t| t.contains("Paused at 42% (resumable)")));

    // When enabled while llama-server runtime is missing, shows Turn off button AND honest amber note.
    let active = Settings {
        grounding_model: "holo3.1:4b".into(),
        ..def
    };
    let mut active_hits = Vec::new();
    let mut active_texts = Vec::new();
    let mut y2 = 0.0_f32;
    while y2 <= probe.content_height {
        let s = layout(
            &active,
            &m,
            &f,
            &View {
                tab: 2,
                scroll: y2,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        active_hits.extend(s.hits.iter().map(|(_, h)| *h));
        active_texts.extend(s.texts().into_iter().map(str::to_string));
        y2 += HEIGHT * 0.5;
    }
    assert!(active_hits.contains(&Hit::DisableGroundingModel));
    assert!(!active_hits.contains(&Hit::UseGroundingModel(0)));
    assert!(
        active_texts
            .iter()
            .any(|t| t.contains("llama.cpp runtime is not installed yet"))
    );
}

#[test]
fn safety_redline_copy_and_voice_coupling_hints_render() {
    let m = Model::new("Ctrl+Space", true, Vec::new());
    let f = facts();

    // Safety tab accurately states that payments, signatures, and passwords still ask even when off.
    let s_safety = layout(
        &Settings {
            confirm_risky: false,
            ..Settings::default()
        },
        &m,
        &f,
        &View {
            tab: 3,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(
        s_safety
            .texts()
            .contains(&"Everything else runs without asking. Off: only payments, signatures and passwords still ask.")
    );

    // Voice tab surfaces honest hints when wake word or share-system-audio are toggled in incompatible modes.
    let voice_st = Settings {
        voice_local: true,
        local_live_voice: false,
        wake_word_enabled: true,
        share_system_audio: true,
        ..Settings::default()
    };
    let probe = layout(
        &voice_st,
        &m,
        &f,
        &View {
            tab: 1,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    let mut voice_texts = Vec::new();
    let mut y = 0.0_f32;
    while y <= probe.content_height {
        let s = layout(
            &voice_st,
            &m,
            &f,
            &View {
                tab: 1,
                scroll: y,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        voice_texts.extend(s.texts().into_iter().map(str::to_string));
        y += HEIGHT * 0.5;
    }
    assert!(voice_texts.iter().any(|t| {
        t == "Turn on Voice stays on this PC and Allow local Live voice above to activate the wake phrase gate."
    }));
    assert!(
        voice_texts
            .iter()
            .any(|t| { t == "Paused while Voice stays on this PC is on (only applies to cloud Live sessions)." })
    );

    // General tab explains DrawingsVisible is paused when DrawingOn is turned off.
    let draw_off = Settings {
        drawing_on: false,
        drawings_visible: true,
        ..Settings::default()
    };
    let s_gen = layout(
        &draw_off,
        &m,
        &f,
        &View {
            tab: 0,
            scroll: 260.0,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    assert!(
        s_gen
            .texts()
            .contains(&"Paused while Let Freefall draw on my screen is off.")
    );

    // Voice tab warns when OpenAI cloud TTS is picked without OPENAI_API_KEY saved.
    let tts_cloud = Settings {
        voice_engine: crate::ui::store::VoiceEngine::OpenAI,
        ..Settings::default()
    };
    let f_no_key = Facts {
        key_saved: &|_| false,
        ..facts()
    };
    let probe_tts = layout(
        &tts_cloud,
        &m,
        &f_no_key,
        &View {
            tab: 1,
            ..View::default()
        },
        &Palette::light(),
        &Estimate,
    );
    let mut tts_texts = Vec::new();
    let mut ty = 0.0_f32;
    while ty <= probe_tts.content_height {
        let s = layout(
            &tts_cloud,
            &m,
            &f_no_key,
            &View {
                tab: 1,
                scroll: ty,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        tts_texts.extend(s.texts().into_iter().map(str::to_string));
        ty += HEIGHT * 0.5;
    }
    assert!(tts_texts.iter().any(|t| {
        t == "Needs OPENAI_API_KEY in Settings > Models > API keys (falls back to this PC's voice until saved)."
    }));
}
