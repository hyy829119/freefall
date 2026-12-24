#[cfg(test)]
use super::super::draw::{Estimate, FieldId, Setting};
use super::*;

#[test]
fn skip_never_passes_the_disclosure_or_permissions() {
    let mut f = Flow::default();
    assert_eq!(f.step, Step::Welcome);
    assert!(!f.can_go_back() && !f.can_skip());
    assert!(f.next(false));
    assert_eq!(f.step, Step::Model);
    assert!(f.can_skip() && f.can_go_back());
    assert_eq!(f.skip_target(), Some(Step::Share));
    assert!(f.skip(false));
    assert_eq!(f.step, Step::Share);
    assert!(!f.can_skip());
    assert!(!f.next(false), "no consent, no way on");
    assert!(!f.may_send(false));
    assert!(f.next(true));
    assert_eq!(f.step, Step::Permissions);
    assert!(!f.can_skip(), "permissions is a gate");
    assert!(f.may_send(true) && !f.may_send(false));
    assert!(f.next(true));
    assert_eq!(f.step, Step::Voice);
    assert_eq!(f.skip_target(), Some(Step::FirstTry));
    assert!(f.next(true));
    assert_eq!(f.step, Step::Modes);
    assert_eq!(f.skip_target(), Some(Step::FirstTry));
    assert!(f.skip(true));
    assert_eq!(f.step, Step::FirstTry);
    assert!(f.can_finish(true) && !f.can_finish(false));
    assert!(f.next(true));
    assert!(f.finished);
    assert!(!f.next(true));
}

#[test]
fn seven_screens_match_the_screenshots() {
    assert_eq!(Step::ALL.len(), 7);
    assert_eq!(Step::Welcome.number(), None);
    assert_eq!(Step::Model.number(), Some(1));
    assert_eq!(Step::Share.number(), Some(2));
    assert_eq!(Step::Permissions.number(), Some(3));
    assert_eq!(Step::Voice.number(), Some(4));
    assert_eq!(Step::Modes.number(), Some(5));
    assert_eq!(Step::FirstTry.number(), Some(6));
    assert!(Step::Share.is_gate() && Step::Permissions.is_gate());
    assert_eq!(Step::from_key("agent"), Some(Step::Model));
    assert_eq!(Step::from_key("practice"), Some(Step::FirstTry));
}

#[test]
fn resume_goes_through_the_gates() {
    assert_eq!(Flow::resume(Some("firstTry"), false).step, Step::Share);
    assert_eq!(Flow::resume(Some("firstTry"), true).step, Step::FirstTry);
    assert_eq!(Flow::resume(Some("modes"), true).step, Step::Modes);
    assert_eq!(Flow::resume(Some("voice"), true).step, Step::Voice);
    assert_eq!(Flow::resume(Some("nonsense"), true).step, Step::Welcome);
    assert_eq!(Flow::resume(None, true).step, Step::Welcome);
}

#[test]
fn the_guide_script() {
    assert_eq!(Guide::at(-1.0), Guide::Idle);
    assert_eq!(Guide::at(0.0), Guide::Asked);
    assert_eq!(Guide::at(2.3), Guide::Typing);
    assert_eq!(Guide::at(100.0), Guide::Done);
    assert!(Guide::Typing.running() && !Guide::Done.running());
}

fn setup<'a>(
    flow: &'a Flow,
    provider: &'a str,
    draft: &'a Draft,
    demo: &'a Demo,
    saved: &'a dyn Fn(&str) -> bool,
) -> Setup<'a> {
    Setup {
        flow,
        provider,
        model: brain::provider(provider).default_model,
        custom_model_url: "",
        custom_model_alias: "",
        custom_allow_http: false,
        custom_url_error: None,
        key_saved: saved,
        chatgpt_sign_in: ChatGptSignIn::Missing,
        local_base_url: None,
        recipients: &[],
        disclosure: "Freefall sends your screen, your voice and the text of the app you are using to OpenAI, while it is running. Memory is on: your requests also carry a short list of your recent tasks and stated preferences, kept only on this PC in ~/.freefall.",
        disclosure_new: None,
        consent: false,
        capture_mode: CaptureMode::Screen,
        private_app: "",
        sending_text: "Shared with OpenAI when you ask: your screen and app text",
        draft,
        grants: [true, false, false],
        check: Phase::Idle,
        mode: Mode::Background,
        confirm_risky: true,
        voice_local: false,
        voice_on: false,
        voice_engine: VoiceEngine::System,
        talk_hotkey: "Ctrl+Space",
        open_at_sign_in: false,
        memory_enabled: true,
        hotkey: "Ctrl+Alt+Space",
        hotkey_note: None,
        guide: Guide::Idle,
        demo,
        demo_note: None,
        clock: 0.0,
        hover: None,
        scroll: 0.0,
        height: HEIGHT,
    }
}

#[test]
fn all_seven_screens_render_with_expected_controls() {
    let draft = Draft::default();
    let demo = Demo::Idle;
    let none = |_: &str| false;

    // 0. Welcome
    let f0 = Flow::walked(Step::Welcome);
    let u = setup(&f0, "OpenAI", &draft, &demo, &none);
    let (s, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    let t = s.texts();
    assert!(t.contains(&"Freefall"));
    assert!(t.contains(&"Get started"));
    assert!(t.contains(&"Six short steps. Change anything later in Settings."));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Primary));

    // 1. Model
    let f1 = Flow::walked(Step::Model);
    let u = setup(&f1, "OpenAI", &draft, &demo, &none);
    let (s, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    let t = s.texts();
    assert!(t.contains(&"Pick your model"));
    assert!(
        t.contains(&"ChatGPT plan")
            && t.contains(&"OpenAI key")
            && t.contains(&"Other providers")
            && t.contains(&"Fully local")
    );
    assert!(t.contains(&"Just looking? Use the Demo model"));
    assert!(s.inputs.iter().any(|i| i.id == FieldId::Key && i.secret));
    assert!(
        s.inputs
            .iter()
            .any(|i| i.id == FieldId::Model && i.value == "gpt-6-luna")
    );

    // 2. What is sent (Private mode without app disables "I understand")
    let f2 = Flow::walked(Step::Share);
    let mut u = setup(&f2, "OpenAI", &draft, &demo, &none);
    u.capture_mode = CaptureMode::App;
    assert!(!u.primary_enabled());
    let (s, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    assert!(s.texts().contains(&"What is sent, and to whom"));
    assert!(s.texts().contains(&"Only One app"));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::PickPrivateApp));
    assert!(!s.hits.iter().any(|(_, h)| *h == Hit::Primary));

    // 3. Permissions
    let f3 = Flow::walked(Step::Permissions);
    let u = setup(&f3, "OpenAI", &draft, &demo, &none);
    let (s, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    assert!(s.texts().contains(&"Let Freefall see, hear and act"));
    assert!(s.texts().contains(&"1 of 3 allowed"));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::OpenPermission(1)));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::OpenPermission(2)));

    // 4. Voice
    let f4 = Flow::walked(Step::Voice);
    let mut u = setup(&f4, "OpenAI", &draft, &demo, &none);
    u.voice_on = true;
    let (s, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    assert!(s.texts().contains(&"Talk to it"));
    assert!(s.texts().contains(&"Found one result"));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::VoiceLocal(true)));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::TestVoice));

    // 5. Modes
    let f5 = Flow::walked(Step::Modes);
    let u = setup(&f5, "OpenAI", &draft, &demo, &none);
    let (s, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    assert!(s.texts().contains(&"How it works with you"));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Mode(Mode::Background)));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Mode(Mode::Guide)));

    // 6. First try
    let f6 = Flow::walked(Step::FirstTry);
    let mut u = setup(&f6, "OpenAI", &draft, &demo, &none);
    u.consent = true;
    let (s, _) = layout(&u, Ob::new(Appearance::Dark), &Estimate);
    assert!(s.texts().contains(&"Try it safely"));
    assert!(s.texts().contains(&"Done"));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::ShowMe));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::OpenAtSignIn)));
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::Memory)));
}

#[test]
fn custom_private_model_onboarding_fields_and_disclosure() {
    let draft = Draft::default();
    let demo = Demo::Idle;
    let none = |_: &str| false;
    let f1 = Flow::walked(Step::Model);
    let mut u = setup(&f1, brain::CUSTOM_PROVIDER, &draft, &demo, &none);
    u.model = "private-qwen-27b";
    u.custom_model_url = "http://10.0.0.5:8080";
    u.custom_model_alias = "Lab Qwen";
    u.custom_allow_http = true;
    u.height = 1000.0;
    assert!(u.real_demo(), "URL + model ready without requiring a key");
    let (s, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    let t = s.texts();
    assert!(t.contains(&"Custom"));
    assert!(t.contains(&"API URL"));
    assert!(t.contains(&"Model alias"));
    assert!(t.contains(&"Model name"));
    assert!(t.contains(&"Allow HTTP (unencrypted)"));
    assert!(t.contains(&"Password / API key"));
    assert!(t.contains(&"Data goes to Lab Qwen (10.0.0.5:8080)"));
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

    // Blank or invalid Custom URL must not claim "Data stays on this PC".
    let mut u_empty = setup(&f1, brain::CUSTOM_PROVIDER, &draft, &demo, &none);
    u_empty.height = 1000.0;
    assert_eq!(
        u_empty.data_line(brain::CUSTOM_PROVIDER),
        "Set an API URL to see where data goes"
    );
    let (s_empty, _) = layout(&u_empty, Ob::new(Appearance::Light), &Estimate);
    assert!(s_empty.texts().contains(&"Set an API URL to see where data goes"));

    // When Custom key is saved, Remove button is offered alongside Replace.
    let saved = |a: &str| a == brain::CUSTOM_MODEL_KEY_ACCOUNT;
    u.key_saved = &saved;
    let (s2, _) = layout(&u, Ob::new(Appearance::Light), &Estimate);
    assert!(s2.hits.iter().any(|(_, h)| *h == Hit::ReplaceKey));
    assert!(s2.hits.iter().any(|(_, h)| *h == Hit::RemoveKey));
}
