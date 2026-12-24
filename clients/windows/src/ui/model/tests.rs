#[cfg(test)]
use super::*;

fn run(m: &mut Model, events: Vec<SessionEvent>) {
    for (i, e) in events.into_iter().enumerate() {
        m.apply(e, i as f64, 1_000_000 + i as i64);
    }
}

#[test]
fn a_task_moves_from_now_to_recent() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    run(
        &mut m,
        vec![
            SessionEvent::Connected {
                brain: "demo".into(),
                voice_local: false,
            },
            SessionEvent::Submitted {
                text: "search   for Jev".into(),
            },
            SessionEvent::Label {
                label: "Working".into(),
                detail: None,
            },
            SessionEvent::Planned {
                cmd_id: "c1".into(),
                line: "click 10 20".into(),
            },
            SessionEvent::Planned {
                cmd_id: "c2".into(),
                line: "type \"Jev\"".into(),
            },
            SessionEvent::Planned {
                cmd_id: "c3".into(),
                line: "task done 1".into(),
            },
        ],
    );
    let t = m.current.as_ref().unwrap();
    assert_eq!(t.title, "search for Jev");
    assert_eq!(
        t.steps.iter().map(|s| (s.text.as_str(), s.status)).collect::<Vec<_>>(),
        vec![
            ("Clicked", StepStatus::Active),
            ("Typed \u{201C}Jev\u{201D}", StepStatus::Todo)
        ]
    );
    assert_eq!(m.buddy, BuddyState::Working);
    assert_eq!(m.status_word().0, "Working");
    m.apply(
        SessionEvent::Result {
            cmd_id: "c1".into(),
            ok: true,
            error: None,
        },
        7.0,
        1_000_007,
    );
    assert_eq!(m.current.as_ref().unwrap().steps[1].status, StepStatus::Active);
    m.apply(
        SessionEvent::Said {
            text: "Found it".into(),
        },
        8.0,
        1_000_008,
    );
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        9.0,
        1_000_009,
    );
    assert!(m.current.is_none());
    assert_eq!(m.recent()[0].title, "search for Jev");
    assert_eq!(m.recent()[0].prompt(), "search   for Jev");
    assert!(m.recent()[0].landed);
    assert_eq!(m.answer.as_deref(), Some("Found it"));
    assert_eq!(m.buddy, BuddyState::Done);
    m.tick(20.0);
    assert_eq!(m.buddy, BuddyState::Idle);
    assert_eq!(m.status_word().0, "Ready");
}

#[test]
fn confirm_countdown_pauses_on_hover_and_expires_closed() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.apply(
        SessionEvent::ConfirmRequested {
            id: "k1".into(),
            summary: "Press Return".into(),
            countdown_s: 5.0,
        },
        1.0,
        100,
    );
    assert_eq!(m.buddy, BuddyState::Waiting);
    m.confirm.as_mut().unwrap().hovering = true;
    assert_eq!(m.tick_confirm(10.0), None);
    assert_eq!(m.confirm.as_ref().unwrap().remaining, 5.0);
    m.confirm.as_mut().unwrap().hovering = false;
    assert_eq!(m.tick_confirm(5.0), Some("k1".into()));
    assert!(m.confirm.is_none());
}

#[test]
fn a_failure_is_said_plainly() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    run(
        &mut m,
        vec![
            SessionEvent::Submitted { text: "x".into() },
            SessionEvent::Ended {
                error: Some("cannot reach the brain: refused".into()),
                stopped: false,
            },
        ],
    );
    assert!(m.answer_is_problem);
    assert!(m.answer.unwrap().contains("can't reach its brain"));
    assert!(!m.history[0].landed);
    assert_eq!(m.buddy, BuddyState::Error);
}

#[test]
fn words_for_lines() {
    assert_eq!(step_words("press ctrl+s").unwrap(), "Pressed control+s");
    assert_eq!(step_words("wait 300").unwrap(), "Waited 300 ms");
    assert_eq!(step_words("say \"hi there\"").unwrap(), "Said \u{201C}hi there\u{201D}");
    assert_eq!(step_words("note \"x\""), None);
    assert_eq!(step_words("box 10 20 30 40").unwrap(), "Highlighted");
    assert_eq!(step_words("copy 10 20 30 40").unwrap(), "Copied area");
    assert_eq!(elapsed(67.0), "1:07");
    assert_eq!(format_duration(0.94), "0.9 s");
    assert_eq!(ago(0, 7200), "2 h");
    assert_eq!(
        pill_words("one two three four five six seven eight nine ten eleven"),
        "one two three four five six seven eight\u{2026}"
    );
}

#[test]
fn sharing_is_named() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    assert_eq!(m.sending_text(), "Your screen and app text stay on this PC");
    m.recipients = vec!["Anthropic".into(), "OpenAI".into()];
    assert_eq!(
        m.sending_text(),
        "Shared with Anthropic and OpenAI when you ask: your screen and app text"
    );
    m.mode = Mode::Background;
    m.target_app = Some("Notepad".into());
    assert_eq!(
        m.sending_text(),
        "Private: Notepad only, shared with Anthropic and OpenAI when you ask"
    );
}

#[test]
fn voice_running_task_and_unreachable_cleanup() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.apply(
        SessionEvent::TaskUpdated {
            title: "Open Notepad".into(),
            state: "running".into(),
            origin: Some("user".into()),
        },
        1.0,
        1000,
    );
    assert!(m.current.is_some());
    m.apply(
        SessionEvent::ConfirmRequested {
            id: "cf_1".into(),
            summary: "Send".into(),
            countdown_s: 3.0,
        },
        2.0,
        1001,
    );
    assert!(m.confirm.is_some());
    m.listening = true;
    m.apply(
        SessionEvent::Unreachable {
            note: "lost brain".into(),
        },
        3.0,
        1002,
    );
    assert!(m.confirm.is_none());
    assert!(!m.listening);
    assert!(m.flight_target.is_none());

    // Stopped when no current task still returns buddy to Idle.
    m.current = None;
    m.set_buddy(BuddyState::Thinking, "Thinking", 4.0);
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: true,
        },
        5.0,
        1004,
    );
    assert_eq!(m.buddy, BuddyState::Idle);
}

#[test]
fn brain_idle_listening_label_never_fakes_active_mic_state() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.apply(
        SessionEvent::Connected {
            brain: "freefall/0.2".into(),
            voice_local: true,
        },
        1.0,
        1000,
    );
    // Brain emits protocol label "Listening" when idle/ready; mic is NOT open.
    m.apply(
        SessionEvent::Label {
            label: "Listening".into(),
            detail: None,
        },
        1.1,
        1000,
    );
    assert_eq!(m.buddy, BuddyState::Idle);
    assert_eq!(m.status_word().0, "Ready");

    // After a task ends with Done, trailing brain "Listening" must not overwrite Done.
    m.apply(SessionEvent::Submitted { text: "hi".into() }, 2.0, 1001);
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        3.0,
        1002,
    );
    assert_eq!(m.buddy, BuddyState::Done);
    m.apply(
        SessionEvent::Label {
            label: "Listening".into(),
            detail: None,
        },
        3.1,
        1002,
    );
    assert_eq!(m.buddy, BuddyState::Done);
    m.tick(6.0);
    assert_eq!(m.buddy, BuddyState::Idle);
    assert_eq!(m.status_word().0, "Ready");

    // When Live or active mic listening IS on, BuddyState::Listening is preserved.
    m.listening = true;
    m.apply(
        SessionEvent::Label {
            label: "Listening".into(),
            detail: None,
        },
        7.0,
        1006,
    );
    assert_eq!(m.buddy, BuddyState::Listening);
    assert_eq!(m.status_word().0, "Listening");
}

#[test]
fn voice_lifecycle_updates_placeholder_and_syncs_transcript_to_ask_field() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");

    m.begin_listening();
    assert_eq!(m.ask_placeholder(), "Listening\u{2026}");

    m.end_listening(true, 1.0);
    assert!(m.transcribing);
    assert_eq!(m.ask_placeholder(), "Transcribing\u{2026}");

    // Stray idle "Listening" label while transcribing must not clear transcribing state.
    m.apply(
        SessionEvent::Label {
            label: "Listening".into(),
            detail: None,
        },
        1.1,
        1000,
    );
    assert!(m.transcribing);
    assert_eq!(m.ask_placeholder(), "Transcribing\u{2026}");

    // Brain starts the transcribed user task -> queues full transcript for the ask field.
    m.apply(
        SessionEvent::TaskUpdated {
            title: "  打开记事本并写一段话  ".into(),
            state: "active".into(),
            origin: Some("user".into()),
        },
        1.3,
        1000,
    );
    assert!(!m.transcribing);
    assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");
    assert_eq!(m.take_pending_ask_text().as_deref(), Some("打开记事本并写一段话"));
    assert_eq!(m.take_pending_ask_text(), None);

    // Task completes -> does not re-queue stale text or enter transcribing again.
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        3.0,
        1002,
    );
    assert!(!m.transcribing);
    assert_eq!(m.take_pending_ask_text(), None);

    // Starting the next voice turn clears any leftover queued text.
    m.begin_listening();
    assert_eq!(m.ask_placeholder(), "Listening\u{2026}");
    assert_eq!(m.take_pending_ask_text(), None);
}

#[test]
fn voice_transcribing_clears_on_error_stop_word_and_timeout() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());

    // Audio error clears transcribing.
    m.begin_listening();
    m.end_listening(true, 1.0);
    m.apply(
        SessionEvent::BrainError {
            code: "audio".into(),
            message: "No speech heard".into(),
        },
        1.4,
        1000,
    );
    assert!(!m.transcribing);
    assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");
    assert_eq!(m.take_pending_ask_text(), None);

    // Spoken stop word emits Paused label without starting a task -> clears transcribing.
    m.begin_listening();
    m.end_listening(true, 2.0);
    m.apply(
        SessionEvent::Label {
            label: "Paused".into(),
            detail: None,
        },
        2.3,
        1001,
    );
    assert!(!m.transcribing);
    assert_eq!(m.take_pending_ask_text(), None);

    // Model-origin task must not overwrite the ask field.
    m.begin_listening();
    m.end_listening(true, 3.0);
    m.apply(
        SessionEvent::TaskUpdated {
            title: "internal subtask".into(),
            state: "active".into(),
            origin: Some("model".into()),
        },
        3.2,
        1002,
    );
    assert!(m.transcribing);
    assert_eq!(m.take_pending_ask_text(), None);

    // Must NOT prematurely time out at 20 s (below the 30 s STT / MaxDuration window),
    // and must still clear once past TRANSCRIBING_TIMEOUT_S.
    m.tick(23.5);
    assert!(m.transcribing);
    m.tick(3.0 + TRANSCRIBING_TIMEOUT_S + 0.5);
    assert!(!m.transcribing);
    assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");
}

#[test]
fn local_live_wake_standby_and_armed_clear_transcribing_and_rearm() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 10.0);
    assert_eq!(m.step_local_live(10.0, false), LocalLiveStep::StartMic);
    m.begin_listening();
    m.end_listening(true, 11.0);
    assert!(m.transcribing);

    // Ambient chatter filtered by offline wake gate -> clears transcribing without error spam and re-arms quickly.
    m.apply(
        SessionEvent::Label {
            label: "Listening".into(),
            detail: Some("wake_standby".into()),
        },
        11.2,
        1000,
    );
    assert!(!m.transcribing);
    assert!(!m.answer_is_problem);
    assert_eq!(m.notice, None);
    assert_eq!(
        m.step_local_live(11.2 + LOCAL_LIVE_QUIET_REARM_S + 0.05, false),
        LocalLiveStep::StartMic
    );

    // Bare wake phrase ("你好 Freefall") arms 15 s window -> clears transcribing and re-arms after TTS finishes.
    m.begin_listening();
    m.end_listening(true, 13.0);
    assert!(m.transcribing);
    m.apply(
        SessionEvent::Said {
            text: "Listening. Say your command.".into(),
        },
        13.2,
        1002,
    );
    m.apply(
        SessionEvent::Label {
            label: "Listening".into(),
            detail: Some("wake_armed".into()),
        },
        13.2,
        1002,
    );
    assert!(!m.transcribing);
    // While TTS is still speaking, waits; once TTS finishes + cooldown, re-opens mic well inside 15 s window.
    assert_eq!(m.step_local_live(13.5, true), LocalLiveStep::None);
    assert_eq!(
        m.step_local_live(13.5 + LOCAL_LIVE_POST_TTS_COOLDOWN_S + 0.05, false),
        LocalLiveStep::StartMic
    );

    // Push-to-talk (non-Local-Live) filtered by wake gate still clears transcribing and explains why via notice.
    let mut ptt = Model::new("Ctrl+Space", true, Vec::new());
    ptt.begin_listening();
    ptt.end_listening(true, 20.0);
    assert!(ptt.transcribing);
    ptt.apply(
        SessionEvent::Label {
            label: "Listening".into(),
            detail: Some("wake_standby".into()),
        },
        20.2,
        1010,
    );
    assert!(!ptt.transcribing);
    assert!(
        ptt.notice
            .as_deref()
            .is_some_and(|n| n.contains("Offline wake phrase gate is on"))
    );
}

#[test]
fn typed_submit_and_live_transcript_ask_field_rules() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());

    // Typed submission does NOT re-populate the ask field on TaskUpdated.
    m.apply(
        SessionEvent::Submitted {
            text: "open calc".into(),
        },
        1.0,
        1000,
    );
    m.apply(
        SessionEvent::TaskUpdated {
            title: "open calc".into(),
            state: "active".into(),
            origin: Some("user".into()),
        },
        1.1,
        1000,
    );
    assert_eq!(m.take_pending_ask_text(), None);

    // Fast instant voice command that lands straight in "done" while idle still syncs.
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        1.5,
        1000,
    );
    m.begin_listening();
    m.end_listening(true, 2.0);
    m.apply(
        SessionEvent::TaskUpdated {
            title: "scroll down".into(),
            state: "done".into(),
            origin: Some("user".into()),
        },
        2.1,
        1001,
    );
    assert!(!m.transcribing);
    assert_eq!(m.take_pending_ask_text().as_deref(), Some("scroll down"));

    // Live user transcript syncs to the ask field; assistant reply does not.
    m.apply(
        SessionEvent::LiveTranscript {
            user: true,
            text: "打开浏览器".into(),
            is_final: true,
        },
        3.0,
        1002,
    );
    assert_eq!(m.take_pending_ask_text().as_deref(), Some("打开浏览器"));
    m.apply(
        SessionEvent::LiveTranscript {
            user: false,
            text: "好的，我来打开。".into(),
            is_final: true,
        },
        3.5,
        1002,
    );
    assert_eq!(m.take_pending_ask_text(), None);
}

#[test]
fn local_live_auto_rearms_after_task_and_pauses_during_tts_speech() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 10.0);
    assert!(m.live && m.local_live && !m.cloud_live());
    assert_eq!(m.live_detail.as_deref(), Some("Local Live (Qwen3-ASR 1.7B)"));

    // Immediate start on first tick.
    assert_eq!(m.step_local_live(10.0, false), LocalLiveStep::StartMic);
    m.begin_listening();
    assert_eq!(m.ask_placeholder(), "Listening\u{2026}");

    // While actively listening with no TTS, tick is a no-op.
    assert_eq!(m.step_local_live(10.5, false), LocalLiveStep::None);

    // 800 ms pause ends turn -> enters transcribing -> waits while task runs.
    m.end_listening(true, 12.0);
    assert_eq!(m.ask_placeholder(), "Transcribing\u{2026}");
    assert_eq!(m.step_local_live(12.2, false), LocalLiveStep::None);
    assert_eq!(m.live_detail.as_deref(), Some("Waiting for reply\u{2026}"));

    // Brain starts user task -> syncs recognized text, still does not re-arm while busy.
    m.apply(
        SessionEvent::TaskUpdated {
            title: "打开记事本".into(),
            state: "active".into(),
            origin: Some("user".into()),
        },
        12.3,
        1000,
    );
    assert_eq!(m.take_pending_ask_text().as_deref(), Some("打开记事本"));
    assert_eq!(m.ask_placeholder(), "Waiting for reply\u{2026}");
    assert_eq!(m.step_local_live(13.0, false), LocalLiveStep::None);

    // Task finishes -> schedules post-task cooldown.
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        14.0,
        1002,
    );
    // If TTS is speaking after the task ends, hold off re-arming until cooldown after TTS finishes.
    assert_eq!(m.step_local_live(14.5, true), LocalLiveStep::None);
    assert_eq!(m.live_detail.as_deref(), Some("Speaking reply \u{2014} mic paused"));
    assert_eq!(m.step_local_live(15.0, true), LocalLiveStep::None);
    // TTS stops at t=15.0 -> cooldown until 15.45.
    assert_eq!(m.step_local_live(15.3, false), LocalLiveStep::None);
    assert_eq!(m.step_local_live(15.46, false), LocalLiveStep::StartMic);

    // If TTS unexpectedly begins while mic is open, pause mic immediately to prevent echo loop.
    m.begin_listening();
    assert_eq!(m.step_local_live(16.0, true), LocalLiveStep::PauseMicForSpeech);
    m.end_listening(false, 16.0);
    assert_eq!(m.step_local_live(16.2, false), LocalLiveStep::None);
    assert_eq!(m.step_local_live(16.46, false), LocalLiveStep::StartMic);
}

#[test]
fn local_live_exits_cleanly_on_stop_word_ended_stopped_and_error_cap() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());

    // 1) Spoken stop word emits Paused label -> exits local Live completely.
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 1.0);
    m.apply(
        SessionEvent::Label {
            label: "Paused".into(),
            detail: None,
        },
        2.0,
        1000,
    );
    assert!(!m.live && !m.local_live);
    assert_eq!(m.step_local_live(5.0, false), LocalLiveStep::None);

    // 2) Ended with stopped=true exits local Live.
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 6.0);
    m.apply(SessionEvent::Submitted { text: "hi".into() }, 6.1, 1001);
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: true,
        },
        6.5,
        1001,
    );
    assert!(!m.live && !m.local_live);

    // 3) Missing key exits local Live immediately.
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 7.0);
    m.apply(
        SessionEvent::BrainError {
            code: "missing_key".into(),
            message: "No API key".into(),
        },
        7.2,
        1002,
    );
    assert!(!m.live && !m.local_live);

    // 4) Transient audio errors retry up to cap, reset on accepted task, and exit on cap.
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 10.0);
    for k in 0..(LOCAL_LIVE_MAX_CONSECUTIVE_ERRORS - 1) {
        m.apply(
            SessionEvent::BrainError {
                code: "audio".into(),
                message: "Ignored background speech noise".into(),
            },
            10.5 + k as f64,
            1005,
        );
        assert!(m.local_live, "transient error {} should keep local Live alive", k + 1);
    }
    // Accepted task resets consecutive error counter.
    m.begin_listening();
    m.end_listening(true, 15.0);
    m.apply(
        SessionEvent::TaskUpdated {
            title: "打开计算器".into(),
            state: "active".into(),
            origin: Some("user".into()),
        },
        15.2,
        1006,
    );
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        16.0,
        1007,
    );
    for _ in 0..LOCAL_LIVE_MAX_CONSECUTIVE_ERRORS {
        m.apply(
            SessionEvent::BrainError {
                code: "audio".into(),
                message: "speech backend failed".into(),
            },
            17.0,
            1008,
        );
    }
    assert!(
        !m.live && !m.local_live,
        "consecutive error cap must stop runaway retries"
    );

    // 5) Stale benign cloud LiveState(on=false) never kills active local Live,
    //    while an error LiveState(on=false, error=Some) exits cleanly without split-brain.
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 20.0);
    m.apply(
        SessionEvent::LiveState {
            on: false,
            provider: None,
            error: None,
        },
        20.1,
        1009,
    );
    assert!(m.live && m.local_live);
    m.apply(
        SessionEvent::LiveState {
            on: false,
            provider: None,
            error: Some("live session closed".into()),
        },
        20.2,
        1010,
    );
    assert!(!m.live && !m.local_live);
    assert_eq!(m.step_local_live(25.0, false), LocalLiveStep::None);
}

#[test]
fn confirm_wait_caps_to_settings_and_handles_invalid_values() {
    assert_eq!(confirm_wait(15.0, 3.0), 3.0);
    assert_eq!(confirm_wait(2.0, 5.0), 2.0);
    assert_eq!(confirm_wait(f64::NAN, 4.0), 4.0);
    assert_eq!(confirm_wait(0.0, 0.0), 10.0);
    assert_eq!(confirm_wait(0.2, 5.0), 1.0);

    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.confirm_countdown_s = 3.0;
    m.apply(
        SessionEvent::ConfirmRequested {
            id: "cf_cap".into(),
            summary: "Send email".into(),
            countdown_s: 30.0,
        },
        1.0,
        1000,
    );
    let c = m.confirm.unwrap();
    assert_eq!(c.total, 3.0);
    assert_eq!(c.remaining, 3.0);
}

#[test]
fn cut_words_handles_cjk_char_boundaries_and_insert_note_lifecycle() {
    // 45 CJK chars with an early ASCII space at char 10 must not chop off 75% of the title.
    let s = format!("{} {}", "中".repeat(10), "文".repeat(35));
    let cut = pill_words(&s);
    assert!(cut.chars().count() >= 35, "cut too aggressively: {cut}");

    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.answer = Some("Hello".into());
    m.answer_note = Some("Inserting\u{2026}".into());
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        1.0,
        1000,
    );
    assert_eq!(m.answer_note.as_deref(), Some("Inserted"));

    // Failed insert keeps its specific error note on subsequent Ended.
    m.answer_note = Some("Inserting\u{2026}".into());
    m.apply(
        SessionEvent::BrainError {
            code: "insert".into(),
            message: "Insert did not run".into(),
        },
        2.0,
        1001,
    );
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: false,
        },
        2.1,
        1001,
    );
    assert_eq!(m.answer_note.as_deref(), Some("Insert did not run"));
}

#[test]
fn enter_approves_only_a_confirmation_it_was_pressed_for() {
    let c = ConfirmPending {
        id: "c1".into(),
        summary: "Send".into(),
        total: 10.0,
        remaining: 10.0,
        hovering: true,
        shown_at: 5.0,
    };
    // Typed ahead: too soon after it appeared.
    assert!(!enter_approves(&c, 5.1, true, true));
    assert!(enter_approves(&c, 5.4, true, true));
    // Text in the ask field: Enter asks it instead.
    assert!(!enter_approves(&c, 6.0, true, false));
    // Another app in front, even with the pointer over the pill.
    assert!(!enter_approves(&c, 6.0, false, true));
}

#[test]
fn pointer_action_holds_flight_target_and_triggers_expiring_click_ripple() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.apply(
        SessionEvent::PointerAction {
            cmd_id: "c1".into(),
            x: 640.0,
            y: 360.0,
            click: true,
        },
        1.0,
        1000,
    );
    assert_eq!(m.flight_target.as_ref().map(|f| (f.x, f.y)), Some((640.0, 360.0)));
    assert_eq!(m.click_ripple_at, Some(1.0));

    // Fast command Result does not immediately yank the Drop off a PointerAction target.
    m.apply(
        SessionEvent::Result {
            cmd_id: "c1".into(),
            ok: true,
            error: None,
        },
        1.01,
        1000,
    );
    assert!(m.flight_target.is_some());

    // Click ripple expires after CLICK_RIPPLE_S, flight target expires after hold window.
    m.tick(1.50);
    assert_eq!(m.click_ripple_at, None);
    assert!(m.flight_target.is_some());
    m.tick(1.80);
    assert_eq!(m.flight_target, None);

    // User stop immediately clears both.
    m.apply(
        SessionEvent::PointerAction {
            cmd_id: "c2".into(),
            x: 100.0,
            y: 200.0,
            click: true,
        },
        2.0,
        1001,
    );
    m.apply(
        SessionEvent::Ended {
            error: None,
            stopped: true,
        },
        2.05,
        1001,
    );
    assert_eq!(m.flight_target, None);
    assert_eq!(m.click_ripple_at, None);
}

#[test]
fn restore_drive_target_respects_mode_and_private_isolation() {
    use crate::ui::store::CaptureMode;
    assert!(should_restore_drive_target(
        Mode::Drive,
        CaptureMode::Screen,
        "",
        Some("WPS")
    ));
    assert!(should_restore_drive_target(Mode::Drive, CaptureMode::Screen, "", None));
    assert!(!should_restore_drive_target(
        Mode::Background,
        CaptureMode::Screen,
        "",
        Some("WPS")
    ));
    assert!(!should_restore_drive_target(
        Mode::DryRun,
        CaptureMode::Screen,
        "",
        Some("WPS")
    ));
    assert!(!should_restore_drive_target(
        Mode::Guide,
        CaptureMode::Screen,
        "",
        Some("WPS")
    ));
    // Private mode fails closed: only restores focus to the bound private_app (stem or .exe/path).
    assert!(should_restore_drive_target(
        Mode::Drive,
        CaptureMode::App,
        "Notepad",
        Some("notepad")
    ));
    assert!(should_restore_drive_target(
        Mode::Drive,
        CaptureMode::App,
        r"C:\Windows\System32\notepad.exe",
        Some("Notepad")
    ));
    assert!(should_restore_drive_target(
        Mode::Drive,
        CaptureMode::App,
        "notepad.EXE",
        Some("notepad.exe")
    ));
    assert!(!should_restore_drive_target(
        Mode::Drive,
        CaptureMode::App,
        "Notepad",
        Some("Chrome")
    ));
    assert!(!should_restore_drive_target(
        Mode::Drive,
        CaptureMode::App,
        "Notepad",
        None
    ));
    assert!(!should_restore_drive_target(
        Mode::Drive,
        CaptureMode::App,
        "",
        Some("Notepad")
    ));
}

#[test]
fn reset_session_state_and_local_live_busy_guard_prevent_lockout() {
    let mut m = Model::new("Ctrl+Space", true, Vec::new());
    m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 1.0);
    m.begin_listening();
    m.apply(
        SessionEvent::Submitted {
            text: "Open WPS".into(),
        },
        1.2,
        1000,
    );
    m.answer_note = Some("Inserting\u{2026}".into());
    // Local Live must pause an unexpectedly open mic while a task is busy.
    assert_eq!(m.step_local_live(1.3, false), LocalLiveStep::PauseMicForSpeech);

    // Stray voice error during an active task surfaces as notice without overwriting buddy to Error.
    m.set_buddy(BuddyState::Working, "Working", 1.4);
    m.apply(
        SessionEvent::BrainError {
            code: "audio_empty".into(),
            message: "No audio".into(),
        },
        1.5,
        1000,
    );
    assert_eq!(m.notice.as_deref(), Some("No audio"));
    assert_eq!(m.buddy, BuddyState::Working);

    // Full session reset clears task, live, local_live, listening, confirm, and Inserting… note.
    m.reset_session_state(2.0);
    assert!(!m.busy());
    assert!(!m.live);
    assert!(!m.local_live);
    assert!(!m.listening);
    assert!(m.confirm.is_none());
    assert!(m.answer_note.is_none());
    assert_eq!(m.buddy, BuddyState::Idle);
}

#[test]
fn uipi_elevation_message_sets_actionable_uipi_note_only_when_not_admin() {
    assert!(is_uipi_elevation_message(
        "uipi: Taskmgr.exe runs as administrator and blocks input from standard Freefall"
    ));
    assert!(is_uipi_elevation_message(
        "Taskmgr.exe runs as administrator and blocks input from standard Freefall; act on it yourself or restart Freefall as administrator"
    ));
    assert!(!is_uipi_elevation_message("Opened Notepad successfully."));

    let mut std_user = Model::new("Ctrl+Space", true, Vec::new());
    std_user.running_as_admin = false;
    std_user.apply(
        SessionEvent::Said {
            text: "Taskmgr.exe runs as administrator and blocks input from standard Freefall; act on it yourself or restart Freefall as administrator".into(),
        },
        1.0,
        100,
    );
    assert!(std_user.uipi_note.is_some());
    assert!(
        std_user.answer.is_none(),
        "avoid duplicating the UIPI banner into the answer card"
    );

    // Submitting a new task clears the previous UIPI notice.
    std_user.apply(
        SessionEvent::Submitted {
            text: "open notepad".into(),
        },
        2.0,
        101,
    );
    assert!(std_user.uipi_note.is_none());

    // Active task ending with an uppercase UIPI error also surfaces the banner without duplicating answer.
    std_user.apply(
        SessionEvent::Ended {
            error: Some("UIPI: regedit.exe runs as administrator and blocks input".into()),
            stopped: false,
        },
        2.5,
        102,
    );
    assert_eq!(
        std_user.uipi_note.as_deref(),
        Some("regedit.exe runs as administrator and blocks input")
    );
    assert!(std_user.answer.is_none());

    // When already running as administrator, never surface a restart-as-admin banner.
    let mut admin = Model::new("Ctrl+Space", true, Vec::new());
    admin.running_as_admin = true;
    admin.apply(
        SessionEvent::Said {
            text: "Taskmgr.exe runs as administrator and blocks input from standard Freefall; act on it yourself or restart Freefall as administrator".into(),
        },
        1.0,
        100,
    );
    assert!(admin.uipi_note.is_none());
}

#[test]
fn frame_timer_interval_drops_to_low_power_when_idle_and_promotes_when_active() {
    let idle = TimerDemand::default();
    assert_eq!(frame_timer_interval_ms(idle), TIMER_IDLE_MS);

    // Settled companion following a stationary pointer runs at gentle 200 ms.
    assert_eq!(
        frame_timer_interval_ms(TimerDemand {
            companion_following: true,
            companion_settled: true,
            ..idle
        }),
        TIMER_COMPANION_REST_MS
    );
    // Moving companion, visible popover, active task, voice, confirm, speech, or overlay -> 16 ms (60 Hz).
    for active in [
        TimerDemand {
            companion_following: true,
            companion_settled: false,
            ..idle
        },
        TimerDemand {
            popover_visible: true,
            ..idle
        },
        TimerDemand { busy: true, ..idle },
        TimerDemand {
            confirm_open: true,
            ..idle
        },
        TimerDemand {
            voice_active: true,
            ..idle
        },
        TimerDemand { speaking: true, ..idle },
        TimerDemand {
            animating_overlay: true,
            ..idle
        },
    ] {
        assert_eq!(frame_timer_interval_ms(active), TIMER_ACTIVE_MS, "{active:?}");
    }
}
