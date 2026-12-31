//! A whole client session against a scripted brain in memory, with the fake
//! OS backends. Nothing on this machine is captured or touched.

use std::time::{Duration, Instant};

use freefall_client_core::backend::{AxAction, Focus};
use freefall_client_core::fakes::{self, FakeHandles};
use freefall_client_core::media;
use freefall_client_core::privacy::{AxNode, CaptureScope, TargetBinding};
use freefall_client_core::protocol::*;
use freefall_client_core::safety::{ConfirmPolicy, Decision, UserEvent, UserEventKind};
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{Client, ClientConfig};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const T: Duration = Duration::from_millis(200);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    /// The next text event from the client (binary frames are returned as `media`).
    fn next(&mut self) -> (String, Value) {
        match self.0.recv(T).unwrap().expect("client sent nothing") {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                (v["type"].as_str().unwrap().to_string(), v["data"].clone())
            }
            Incoming::Binary(b) => {
                let (kind, ts, seq, _) = media::decode(&b).unwrap();
                ("media".into(), json!({"kind": kind as u8, "ts": ts, "seq": seq}))
            }
            Incoming::Closed => panic!("closed"),
        }
    }
    fn expect(&mut self, kind: &str) -> Value {
        let (k, d) = self.next();
        assert_eq!(k, kind, "{d}");
        d
    }
    fn idle(&mut self) -> bool {
        self.0.recv(Duration::from_millis(20)).unwrap().is_none()
    }
}

fn session(mode: Mode, private: bool) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(private.then_some(APP));
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = mode;
    if private {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
    }
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    assert_eq!(create["mode"], json!(mode.as_str()));
    (c, brain, handles)
}

fn command(brain: &mut Brain, c: &mut Client<MemTransport>, cmds: Value) -> Vec<Value> {
    brain.say("computer.commands", json!({ "cmds": cmds }));
    c.pump(T).unwrap();
    brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone()
}

fn button(title: &str, rect: [i64; 4], enabled: bool) -> AxNode {
    AxNode {
        role: "button".into(),
        title: Some(title.into()),
        enabled,
        owner: Some(APP),
        rect,
        ..Default::default()
    }
}

#[test]
fn frames_say_they_were_captured_after_the_inputs_before_them() {
    // The brain's settle counts a frame captured after a command's `at` as
    // showing that command, even when the frame beats the acknowledgement.
    let (mut c, mut brain, _h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let first = brain.expect("media.frame.meta")["captured"].as_f64().unwrap();
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"}]),
    );
    let at = r[0]["at"].as_f64().unwrap();
    assert!(first <= at);
    std::thread::sleep(Duration::from_millis(2));
    assert!(c.capture_once().unwrap());
    let ts = brain.expect("media")["ts"].as_f64().unwrap();
    let captured = brain.expect("media.frame.meta")["captured"].as_f64().unwrap();
    assert!(at < captured && captured <= ts, "{at} < {captured} <= {ts}");
}

#[test]
fn commands_inherit_the_batch_frame_unless_they_name_their_own() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    assert_eq!(brain.expect("media")["seq"], 1);
    brain.expect(ev::FRAME_META);
    let mut send = |batch| {
        brain.say(ev::COMMANDS, batch);
        c.pump(T).unwrap();
        brain.expect(ev::COMMAND_RESULTS)["results"].take()
    };

    let results = send(json!({"frame_seq": 1, "cmds": [
        {"cmd_id": "batch", "line": "click 10 20"},
        {"cmd_id": "legacy", "line": "click 10 20", "seq": 99},
        {"cmd_id": "own", "line": "click 10 20", "frame_seq": 0, "seq": 1}
    ]}));
    assert_eq!(results[0]["ok"], true, "{results}");
    assert_eq!(results[0]["observed"]["planned"][0], "mouse_move 10.5 20.5");
    assert_eq!(results[1]["ok"], true);
    assert_eq!(results[2]["error"], "no_frame_mapping");

    let results = send(json!({"frame_seq": 99, "cmds": [
        {"cmd_id": "override", "line": "click 10 20", "frame_seq": 1},
        {"cmd_id": "unavailable", "line": "click 10 20", "seq": 1}
    ]}));
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["error"], "no_frame_mapping");

    let results = send(json!({"cmds": [
        {"cmd_id": "legacy", "line": "click 10 20", "seq": 1},
        {"cmd_id": "missing", "line": "click 10 20"}
    ]}));
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["error"], "no_frame_mapping");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn full_screen_dry_run_plans_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    assert_eq!(brain.expect("media")["seq"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!((meta["width"].clone(), meta.get("region")), (json!(1280), None));
    assert!(brain.idle(), "no element table without a bound target");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c2", "line": "type \"hello\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c3", "line": "say \"hi\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c4", "line": "click 640 360", "frame_seq": 99, "mode": "dry-run"},
            {"cmd_id": "c5", "line": "click 640 360", "frame_seq": 1, "mode": "drive"},
            {"cmd_id": "c6", "line": "press #1", "frame_seq": 1, "mode": "dry-run", "element": {"table": "t1", "n": 1}},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert_eq!(
        r[0]["observed"]["planned"],
        json!(["mouse_move 640.5 360.5", "mouse_down left", "mouse_up left"])
    );
    assert_eq!(r[1]["observed"]["planned"], json!(["unicode 5 chars"]));
    assert_eq!(r[2]["observed"]["via"], json!("noop"));
    assert_eq!(r[3]["error"], json!("no_frame_mapping"));
    assert!(r[4]["error"].as_str().unwrap().starts_with("bad_command: mode drive"));
    assert_eq!(r[5]["error"], json!("no_target_app"));
    assert!(h.posted.borrow().is_empty(), "dry-run never posts");
    assert!(h.ax_reads.borrow().is_empty(), "no app is read without a target");
}

#[test]
fn coordinate_free_commands_never_fail_with_no_frame_mapping_when_frames_evict() {
    let (mut c, mut brain, _h) = session(Mode::DryRun, false);
    // Capture past KEEP_FRAMES (256) so frame_seq=1 rolls out while frame_seq=20 stays retained.
    let total = freefall_client_core::session::KEEP_FRAMES + 6;
    for _ in 0..total {
        assert!(c.capture_once().unwrap());
        let _ = brain.expect("media");
        let _ = brain.expect("media.frame.meta");
    }
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "t1", "line": "type \"一二三\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "p1", "line": "press return", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "k1", "line": "click 100 100", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "k2", "line": "click 100 100", "frame_seq": 20, "mode": "dry-run"},
        ]),
    );
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert_eq!(r[0]["observed"]["planned"], json!(["unicode 3 chars"]));
    assert_eq!(r[1]["ok"], json!(true), "{r:?}");
    // Coordinate commands still enforce exact frame_seq presence: seq=1 evicted, seq=20 retained in ring.
    assert_eq!(r[2]["error"], json!("no_frame_mapping"));
    assert_eq!(r[3]["ok"], json!(true), "{r:?}");
    // `hold` / `release` with an unknown frame_seq also succeed without needing a mapping.
    let hr = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "h1", "line": "hold shift", "frame_seq": 9999, "mode": "dry-run"},
            {"cmd_id": "r1", "line": "release shift", "frame_seq": 9999, "mode": "dry-run"},
        ]),
    );
    assert_eq!(hr[0]["ok"], json!(true), "{hr:?}");
    assert_eq!(hr[1]["ok"], json!(true), "{hr:?}");
}

#[test]
fn confirmations_are_denied_and_queries_never_read_other_apps() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert_eq!(c.cfg.confirm, ConfirmPolicy::Deny);
    brain.say(
        "confirm.request",
        json!({"confirm_id": "k1", "cmd_id": "c1", "summary": "press return (send)", "countdown_s": 60}),
    );
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k1", "approved": false})
    );
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("ax.result"),
        json!({"query_id": "q1", "app": null, "elements": []})
    );
    assert!(h.ax_reads.borrow().is_empty());
}

#[test]
fn private_background_session_acts_on_the_target_without_the_pointer() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.borrow_mut().extend([
        button("Search", [600, 300, 80, 30], true),
        button("Later", [100, 100, 80, 30], false),
    ]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["region"], json!([92.0, 92.0, 816.0, 516.0]));
    assert_eq!(meta["windows"], json!(1));
    let table = brain.expect("ax.elements");
    assert_eq!(table["table"], json!("t1"));
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["enabled"], json!(false));
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    assert_eq!(brain.expect("ax.elements")["unchanged"], json!(true));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c2", "line": "type #1 \"Jev\"", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c3", "line": "press #2", "frame_seq": 2, "mode": "background", "element": el(2)},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 2, "mode": "background", "element": {"table": "t9", "n": 1}},
            {"cmd_id": "c5", "line": "click 10 10", "frame_seq": 2, "mode": "background"},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[1]["observed"]["via"], json!("ax-insert"));
    assert_eq!(r[2]["error"], json!("element_disabled"));
    assert_eq!(r[3]["error"], json!("stale_target"));
    assert_eq!(r[4]["observed"]["via"], json!("pid-events"));
    assert_eq!(h.acted.borrow().len(), 2);
    assert!(h.posted.borrow().iter().all(|(m, _)| *m == Mode::Background));

    // The element moved: the old table no longer holds.
    h.tree.borrow_mut()[0].rect = [10, 10, 80, 30];
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c6", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)}]),
    );
    assert_eq!(r[0]["error"], json!("stale_target"));
    // Queries answer with the target's elements only.
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    let res = brain.expect("ax.result");
    assert_eq!(res["app"], json!("FixtureApp"));
    assert_eq!(res["elements"].as_array().unwrap().len(), 2);
    assert!(h.ax_reads.borrow().iter().all(|b| *b == APP));
}

#[test]
fn an_element_command_cannot_follow_an_ok_button_into_another_dialog() {
    let tree = |dialog: Option<&str>, x| {
        let ok = button("OK", [x, 300, 80, 30], true);
        match dialog {
            Some(title) => AxNode {
                role: "window".into(),
                title: Some(title.into()),
                owner: Some(APP),
                rect: [0, 0, 800, 480],
                layer: Some("dialog".into()),
                children: vec![ok],
                ..Default::default()
            },
            None => ok,
        }
    };
    let open = Some("Open document?");
    let discard = Some("Discard changes?");
    for (before, after, x, stale) in [
        (open, open, 600, false),
        (open, open, 605, true),
        (open, discard, 600, true),
        (None, discard, 600, true),
        (open, None, 600, true),
    ] {
        let (mut c, mut brain, h) = session(Mode::Background, true);
        h.tree.borrow_mut().push(tree(before, 600));
        assert!(c.capture_once().unwrap());
        brain.expect("media");
        brain.expect("media.frame.meta");
        let table = brain.expect("ax.elements");
        assert_eq!(table["elements"][0]["layer"], json!(before.map(|_| "dialog")));

        h.tree.borrow_mut()[0] = tree(after, x);
        let result = command(
            &mut brain,
            &mut c,
            json!([{
                "cmd_id": "c1",
                "line": "press #1",
                "frame_seq": 1,
                "mode": "background",
                "element": {"table": table["table"], "n": 1}
            }]),
        );
        if stale {
            assert_eq!(result[0]["error"], "stale_target", "{before:?} -> {after:?}");
            assert!(h.acted.borrow().is_empty());
            assert!(h.posted.borrow().is_empty());
            assert!(!c.stopped());
        } else {
            assert_eq!(result[0]["observed"]["via"], "ax-press");
            assert_eq!(h.acted.borrow().len(), 1);
        }
    }
}

#[test]
fn background_refuses_focus_stealing_element_lines_and_says_why() {
    // #747: in Background mode a focus line, or a press on a text field (which
    // focuses it), would pull the target to the front. The client refuses it
    // before the backend is called, and the refusal goes back to the brain as
    // a failed result with a reason, never dropped.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    // The refusal is Windows-scoped (#747 / #753): Linux Background acts via focus.
    c.cfg.platform = Some("windows".into());
    let field = AxNode {
        role: "field".into(),
        title: Some("Name".into()),
        enabled: true,
        owner: Some(APP),
        rect: [300, 400, 200, 30],
        ..Default::default()
    };
    h.tree
        .borrow_mut()
        .extend([button("Search", [600, 300, 80, 30], true), field]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let table = brain.expect("ax.elements");
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["role"], json!("field"));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "focus #1", "frame_seq": 1, "mode": "background", "element": el(1)},
            {"cmd_id": "c2", "line": "press #2", "frame_seq": 1, "mode": "background", "element": el(2)},
            {"cmd_id": "c3", "line": "focus #2", "frame_seq": 1, "mode": "background", "element": el(2)},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 1, "mode": "background", "element": el(1)},
            {"cmd_id": "c5", "line": "type #2 \"Ada\"", "frame_seq": 1, "mode": "background", "element": el(2)},
        ]),
    );
    assert_eq!(r.len(), 5, "every line gets a result: {r:?}");
    for (i, id) in ["c1", "c2", "c3"].iter().enumerate() {
        assert_eq!(r[i]["cmd_id"], json!(id));
        assert_eq!(r[i]["ok"], json!(false), "{id} is refused: {}", r[i]);
        let why = r[i]["error"].as_str().expect("a refusal carries its reason");
        assert!(why.starts_with("background_focus: "), "{why}");
        assert!(why.contains("Drive mode"), "the reason says what to do instead: {why}");
    }
    // Pressing a button and typing into a field still run in Background.
    assert_eq!(r[3]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[4]["observed"]["via"], json!("ax-insert"));
    let acted = h.acted.borrow();
    assert_eq!(acted.len(), 2, "the refused lines never reached the backend: {acted:?}");
    assert!(acted.iter().all(|(_, a)| *a != AxAction::Focus));
}

#[test]
fn private_capture_stops_for_good_when_the_pid_is_reused() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    h.alive.borrow_mut().insert(APP.pid, 999); // same pid, another process
    assert!(!c.capture_once().unwrap());
    h.alive.borrow_mut().insert(APP.pid, APP.start_time);
    assert!(!c.capture_once().unwrap(), "latched");
    assert!(brain.idle(), "nothing sent after the guard tripped");
    assert_eq!(*h.grabs.borrow(), 2);
    assert!(c.log.iter().any(|l| l.contains("pid was reused")));
}

#[test]
fn escape_twice_nacks_and_stops_every_later_command() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    let esc = |t| UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    };
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.4)).unwrap(), Decision::KillAll);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": [], "released": []})
    );
    assert!(c.stopped());
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]),
    );
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.posted.borrow().is_empty());
    assert!(!c.capture_once().unwrap());
}

#[test]
fn guide_mode_refuses_every_acting_command_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::Guide, true);
    h.tree.borrow_mut().push(button("Search", [600, 300, 80, 30], true));
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    let el = json!({"table": "t1", "n": 1});
    // A brain (buggy or compromised) sending acting lines in guide: every one refused here.
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c2", "line": "press return", "frame_seq": 1},
            {"cmd_id": "c3", "line": "type \"hi\"", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 1, "mode": "guide", "element": el},
            {"cmd_id": "c5", "line": "focus #1", "frame_seq": 1, "mode": "guide", "element": el},
            {"cmd_id": "c6", "line": "scroll 10 10 0 3", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c7", "line": "say \"It is the blue button\"", "frame_seq": 1, "mode": "guide"},
        ]),
    );
    for res in &r[..6] {
        assert_eq!(res["ok"], json!(false), "{res}");
        assert_eq!(res["error"], json!("bad_command: guide mode never acts"), "{res}");
    }
    assert_eq!(r[6]["observed"]["via"], json!("noop"), "say is not input");
    assert!(h.posted.borrow().is_empty(), "nothing posted in guide");
    assert!(h.acted.borrow().is_empty(), "no accessibility action in guide");
}

#[test]
fn windows_private_session_announces_the_selected_display_before_the_first_frame() {
    use freefall_client_core::backend::{Capture, Frame};
    use freefall_client_core::privacy::{CapturePlan, WindowInfo};

    struct Screens(fakes::FakeCapture);

    impl Capture for Screens {
        fn displays(&self) -> Vec<DisplayInfo> {
            let screen = |id, origin| DisplayInfo {
                id,
                origin,
                ..self.0.display.clone()
            };
            vec![
                screen(1, [0.0, 0.0]),
                screen(3, [1280.0, 0.0]),
                screen(7, [-1280.0, -200.0]),
            ]
        }
        fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
            let d = self.displays().into_iter().find(|d| d.id == display)?;
            Some([d.origin[0], d.origin[1], d.width_pt, d.height_pt])
        }
        fn windows(&self) -> Vec<WindowInfo> {
            vec![WindowInfo {
                owner: APP,
                rect: [-1280.0, -200.0, 1280.0, 800.0],
                on_screen: true,
            }]
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            self.0.grab(display, plan)
        }
    }

    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "test"}));
    let (mut backends, h) = fakes::backends(Some(APP));
    backends.capture = Box::new(Screens(fakes::FakeCapture {
        owner: Some(APP),
        ..Default::default()
    }));
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.scope = CaptureScope::Private {
        display: 7,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    let create: SessionCreate = serde_json::from_value(brain.expect("session.create")).unwrap();
    assert_eq!(create.displays.iter().map(|d| d.id).collect::<Vec<_>>(), [7, 1, 3]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["display"], 7);
    assert_eq!(meta["region"], json!([-1280.0, -200.0, 1280.0, 800.0]));
    brain.expect("ax.elements");
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "p", "line": "click 10 10", "frame_seq": 1, "mode": "dry-run"}]),
    );
    assert_eq!(r[0]["observed"]["planned"][0], "mouse_move -1269.5 -189.5");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn each_capture_cycle_reads_the_live_display_layout() {
    // Public #748: a monitor moved after startup. The session refreshes the
    // layout before it reads bounds, so the frame's region follows the
    // monitor instead of the startup coordinates (Private mode found no
    // target window there before).
    use freefall_client_core::backend::{Capture, Frame};
    use freefall_client_core::privacy::{CapturePlan, WindowInfo};
    use std::cell::Cell;
    use std::rc::Rc;

    struct Moving {
        inner: fakes::FakeCapture,
        /// Where the OS has the monitor now; `live` catches up on refresh.
        os: Rc<Cell<[f64; 2]>>,
        live: [f64; 2],
    }

    impl Capture for Moving {
        fn refresh(&mut self) {
            self.live = self.os.get();
        }
        fn displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                origin: self.live,
                ..self.inner.display.clone()
            }]
        }
        fn display_bounds(&self, _display: u32) -> Option<[f64; 4]> {
            let d = &self.inner.display;
            Some([self.live[0], self.live[1], d.width_pt, d.height_pt])
        }
        fn windows(&self) -> Vec<WindowInfo> {
            // Windows are always read live, as on Windows.
            let o = self.os.get();
            vec![WindowInfo {
                owner: APP,
                rect: [o[0] + 10.0, o[1] + 10.0, 400.0, 300.0],
                on_screen: true,
            }]
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            self.inner.grab(display, plan)
        }
    }

    let os = Rc::new(Cell::new([0.0, 0.0]));
    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "test"}));
    let (mut backends, _h) = fakes::backends(Some(APP));
    backends.capture = Box::new(Moving {
        inner: fakes::FakeCapture {
            owner: Some(APP),
            ..Default::default()
        },
        os: os.clone(),
        live: [0.0, 0.0],
    });
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(
        brain.expect("media.frame.meta")["region"],
        json!([2.0, 2.0, 416.0, 316.0])
    );
    brain.expect("ax.elements");

    // The user moves the monitor 1280 points right and 200 down. The
    // window keeps its place on it; the region (8 points of padding)
    // follows.
    os.set([1280.0, 200.0]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(
        brain.expect("media.frame.meta")["region"],
        json!([1282.0, 202.0, 416.0, 316.0])
    );
}

#[test]
fn buffered_pre_click_frame_carries_its_earlier_acquisition_time() {
    use freefall_client_core::backend::{Capture, Frame};
    use freefall_client_core::privacy::{CapturePlan, WindowInfo};
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Instant;

    struct Buffered {
        inner: fakes::FakeCapture,
        queued_at: Rc<Cell<Option<Instant>>>,
    }

    impl Capture for Buffered {
        fn displays(&self) -> Vec<DisplayInfo> {
            self.inner.displays()
        }
        fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
            self.inner.display_bounds(display)
        }
        fn windows(&self) -> Vec<WindowInfo> {
            self.inner.windows()
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            let mut f = self.inner.grab(display, plan)?;
            f.captured_at = self.queued_at.get();
            Ok(f)
        }
    }

    let queued_at = Rc::new(Cell::new(None));
    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "test"}));
    let (mut backends, _h) = fakes::backends(Some(APP));
    backends.capture = Box::new(Buffered {
        inner: fakes::FakeCapture {
            owner: Some(APP),
            windows: vec![WindowInfo {
                owner: APP,
                rect: [10.0, 10.0, 400.0, 300.0],
                on_screen: true,
            }],
            ..Default::default()
        },
        queued_at: queued_at.clone(),
    });
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.mode = Mode::Background;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    brain.expect("session.create");

    // Frame A arrives at startup.
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    brain.expect("ax.elements");

    // Frame B is already queued in WGC/PipeWire before the click runs (#1733).
    std::thread::sleep(Duration::from_millis(10));
    queued_at.set(Some(Instant::now()));
    std::thread::sleep(Duration::from_millis(10));

    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "click 100 100", "frame_seq": 1, "mode": "background"}]}),
    );
    c.pump(T).unwrap();
    let results = brain.expect("computer.command.results");
    let click_at = results["results"][0]["at"].as_f64().unwrap();

    // Capturing after the click drains pre-click frame B: its reported
    // `captured` timestamp must remain strictly earlier than `click_at`.
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    let captured = meta["captured"].as_f64().unwrap();
    assert!(
        captured < click_at,
        "pre-click buffered frame ({captured}) must stay earlier than click ({click_at})"
    );
}

#[test]
fn session_create_carries_the_platform() {
    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(
        ClientConfig::new("freefall-windows/0.1"),
        client_end,
        fakes::backends(None).0,
    );
    c.start(Duration::from_secs(1)).unwrap();
    assert_eq!(brain.expect("session.create")["platform"], json!("windows"));
    let (_, mut brain2) = {
        let (client_end, brain_end) = mem_pair();
        let mut b = Brain(brain_end);
        b.say("session.created", json!({"session": "s_2", "brain": "freefall/0.2"}));
        let mut c = Client::new(
            ClientConfig::new("freefall-test/0.1"),
            client_end,
            fakes::backends(None).0,
        );
        c.start(Duration::from_secs(1)).unwrap();
        (c, b)
    };
    assert_eq!(
        brain2.expect("session.create").get("platform"),
        None,
        "absent means macos"
    );
}

fn drive_session() -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(None);
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    (c, brain, handles)
}

fn cmd(id: &str, line: &str) -> Value {
    json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "drive"})
}

/// A monitor that hands out one batch of user events per poll, in order.
fn monitor(polls: Vec<Vec<UserEvent>>) -> Box<dyn FnMut() -> Vec<UserEvent>> {
    let mut polls = polls.into_iter();
    Box::new(move || polls.next().unwrap_or_default())
}

const CLICK: UserEvent = UserEvent {
    kind: UserEventKind::MouseDown,
    tag: 0,
    t: 1.0,
};

fn esc(t: f64) -> UserEvent {
    UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    }
}

#[test]
fn escape_twice_releases_what_the_agent_holds() {
    let (mut c, mut brain, h) = drive_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c1", "hold control"), cmd("c2", "hold mouse")]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    assert_eq!(h.held.borrow().names(), ["control", "mouse_left"]);
    c.on_user_event(esc(1.0)).unwrap();
    // The first Esc while the agent holds keys is already a takeover: it lets go.
    let first = brain.expect("computer.input.nack");
    assert_eq!(first["scope"], json!("user-input"));
    assert_eq!(first["released"], json!(["control", "mouse_left"]));
    assert_eq!(c.on_user_event(esc(1.3)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    assert!(h.held.borrow().is_empty());
    let posted = h.posted.borrow();
    let tail: Vec<String> = posted.iter().rev().take(2).map(|(_, e)| e.to_string()).collect();
    assert_eq!(
        tail,
        ["key_up control", "mouse_up left"],
        "button up, then the key, actually posted"
    );
}

#[test]
fn a_stop_mid_drag_lets_go_where_the_button_went_down() {
    // Esc twice, a takeover or exit while the agent drags: letting go over
    // whatever the pointer was dragged onto would fire it.
    let lines = ["move 10 72", "hold mouse", "move 640 360"];
    for stop in ["esc", "exit"] {
        let (mut c, mut brain, h) = drive_session();
        let batch: Vec<Value> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| cmd(&format!("c{i}"), l))
            .collect();
        let r = command(&mut brain, &mut c, json!(batch));
        assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
        let down = h.posted.borrow()[0].1.to_string(); // the move before the button went down
        if stop == "esc" {
            c.on_user_event(esc(1.0)).unwrap();
        } else {
            drop(c);
        }
        let posted = h.posted.borrow();
        let tail: Vec<String> = posted.iter().rev().take(2).rev().map(|(_, e)| e.to_string()).collect();
        assert_eq!(tail, [down.as_str(), "mouse_up left"], "{stop}");
        assert!(h.held.borrow().is_empty());
    }
    // The brain's own `release all` ends the drag where the pointer is.
    let (mut c, mut brain, h) = drive_session();
    let mut batch: Vec<Value> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| cmd(&format!("c{i}"), l))
        .collect();
    batch.push(cmd("c9", "release all"));
    command(&mut brain, &mut c, json!(batch));
    let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(posted.len(), 4, "{posted:?}"); // no move back
    assert_eq!(posted[3], "mouse_up left");
}

#[test]
fn windows_preview_plans_typing_during_pointer_motion_but_escape_twice_still_stops() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    c.cfg.platform = Some("windows".into());
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect(ev::FRAME_META);
    let typing = json!([{"cmd_id": "c1", "line": "type \"olá do freefall\"", "frame_seq": 1, "mode": "dry-run"}]);
    let motion = |t| UserEvent {
        kind: UserEventKind::MouseMove,
        tag: 0,
        t,
    };
    let motion_at = |x, y, t| UserEvent {
        kind: UserEventKind::MouseMoveAt { x, y },
        tag: 0,
        t,
    };
    c.set_user_monitor(monitor(vec![vec![
        motion(1.0),
        motion_at(10.0, 20.0, 1.05),
        motion_at(80.0, 90.0, 1.1),
    ]]));
    let result = command(&mut brain, &mut c, typing);
    assert_eq!(result[0]["observed"]["planned"], json!(["unicode 15 chars"]));

    c.set_user_monitor(monitor(vec![vec![esc(2.0)]]));
    brain.say(ev::COMMANDS, json!({"cmds": [{"cmd_id": "c2", "line": "wait 5000"}]}));
    c.pump(T).unwrap();
    assert_eq!(brain.expect(ev::INPUT_NACK)["scope"], "user-input");
    assert_eq!(brain.expect(ev::COMMAND_RESULTS)["results"][0]["ok"], false);
    assert_eq!(c.on_user_event(esc(2.1)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect(ev::INPUT_NACK)["scope"], "escape");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn disabling_interrupt_on_input_ignores_takeover_but_escape_twice_still_kills() {
    let (mut c, mut brain, h) = drive_session();
    c.cfg.interrupt_on_input = false;
    c.set_user_monitor(monitor(vec![vec![], vec![CLICK]]));
    let results = command(&mut brain, &mut c, json!([cmd("c1", "press a"), cmd("c2", "press b")]));
    assert!(results.iter().all(|r| r["ok"] == json!(true)), "{results:?}");
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.2)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect(ev::INPUT_NACK)["scope"], "escape");
    assert!(c.stopped());
    assert!(!h.posted.borrow().is_empty());
}

#[test]
fn pointer_handler_reports_click_move_and_drag_in_drive_and_dry_run() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let hints = Rc::new(RefCell::new(Vec::new()));
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect(ev::FRAME_META);
    let h_ref = hints.clone();
    c.set_pointer_handler(Box::new(move |hint| h_ref.borrow_mut().push(hint)));
    let res = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "move 100 100", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c2", "line": "click 200 150", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c3", "line": "drag 100 100 300 250", "frame_seq": 1, "mode": "dry-run"}
        ]),
    );
    assert!(res.iter().all(|r| r["ok"] == json!(true)));
    let got = hints.borrow();
    assert_eq!(got.len(), 4);
    assert_eq!(got[0].cmd_id, "c1");
    assert!(!got[0].click);
    assert_eq!(got[1].cmd_id, "c2");
    assert!(got[1].click);
    assert_eq!(got[2].cmd_id, "c3");
    assert!(got[2].click);
    assert_eq!(got[3].cmd_id, "c3");
    assert!(!got[3].click);
    assert!((got[3].x - got[2].x).abs() > 1.0);
}

#[test]
fn takeover_fires_while_a_batch_runs_and_the_rest_never_runs() {
    let (mut c, mut brain, h) = drive_session();
    // Nothing before c1; the user clicks before c2.
    c.set_user_monitor(monitor(vec![vec![], vec![CLICK]]));
    brain.say(
        "computer.commands",
        json!({"cmds": [cmd("c1", "hold shift"), cmd("c2", "press a"), cmd("c3", "press b")]}),
    );
    c.pump(T).unwrap();
    let nack = brain.expect("computer.input.nack");
    assert_eq!(
        nack,
        json!({"scope": "user-input", "cmd_ids": ["c2", "c3"], "released": ["shift"]})
    );
    let results = brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(results[0]["ok"], json!(true));
    for r in &results[1..] {
        assert_eq!(r["error"], json!("bad_command: interrupted by the user"));
    }
    let keys: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(
        keys,
        ["key_down shift", "key_up shift"],
        "c2 and c3 never posted, shift let go"
    );
}

#[test]
fn escape_twice_mid_batch_stops_before_the_next_command_in_any_mode() {
    // Background: takeover is off, Esc twice still stops the batch at once.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    c.set_user_monitor(monitor(vec![vec![], vec![esc(1.0), esc(1.2)]]));
    let bg = |id: &str, n: u32| json!({"cmd_id": id, "line": format!("click {n} {n}"), "frame_seq": 1, "mode": "background"});
    brain.say(
        "computer.commands",
        json!({"cmds": [bg("c1", 10), bg("c2", 20), bg("c3", 30)]}),
    );
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": ["c2", "c3"], "released": []})
    );
    let results = brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        results.iter().map(|r| r["ok"].as_bool().unwrap()).collect::<Vec<_>>(),
        [true, false, false]
    );
    assert!(c.stopped());
    assert_eq!(h.posted.borrow().len(), 3, "only c1's move, down and up");
    // Every later batch is refused.
    let r = command(&mut brain, &mut c, json!([bg("c4", 40)]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    assert_eq!(h.posted.borrow().len(), 3);
}

#[test]
fn the_runner_loop_sees_takeover_while_the_agent_holds_a_key() {
    // Between brain messages nothing is in flight; a held key still makes the agent busy.
    let (mut c, mut brain, h) = drive_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold control")]));
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    assert_eq!(brain.expect("computer.input.nack")["released"], json!(["control"]));
    assert!(h.held.borrow().is_empty());
    // Nothing held, nothing in flight: a click is the user's own business.
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
}

#[test]
fn background_mode_never_takes_over_but_esc_twice_still_stops() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    c.set_user_monitor(monitor(vec![vec![], vec![CLICK], vec![CLICK]]));
    let bg = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "background"});
    let r = command(
        &mut brain,
        &mut c,
        json!([bg("c1", "click 10 10"), bg("c2", "click 20 20")]),
    );
    assert!(
        r.iter().all(|r| r["ok"] == json!(true)),
        "the user keeps working elsewhere: {r:?}"
    );
    assert_eq!(h.posted.borrow().len(), 6);
    c.set_user_monitor(monitor(vec![vec![esc(2.0), esc(2.2)]]));
    assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
    assert!(c.stopped());
}

#[test]
fn a_failed_post_releases_and_so_do_release_all_and_exit() {
    let (mut c, mut brain, h) = drive_session();
    // Windows cuts the post short after the first event of `press control+c`.
    *h.fail_after.borrow_mut() = Some(1);
    let r = command(&mut brain, &mut c, json!([cmd("c1", "press control+c")]));
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.held.borrow().is_empty(), "control was let go");
    assert!(
        h.released.borrow().contains(&vec!["control".to_string()]),
        "{:?}",
        h.released.borrow()
    );
    assert_eq!(h.posted.borrow().last().unwrap().1.to_string(), "key_up control");
    // `release all` lets go of everything.
    command(&mut brain, &mut c, json!([cmd("c2", "hold shift")]));
    let r = command(&mut brain, &mut c, json!([cmd("c3", "release all")]));
    assert_eq!(r[0]["observed"]["released"], json!(["shift"]));
    // Exit (or an error unwinding the client) lets go too.
    command(&mut brain, &mut c, json!([cmd("c4", "hold option")]));
    drop(c);
    assert_eq!(h.released.borrow().last().unwrap(), &vec!["option".to_string()]);
    assert!(h.held.borrow().is_empty());
}

#[test]
fn open_is_planned_in_dry_run_and_never_leaves_the_target() {
    let open = |name: &str, mode: &str| json!([{"cmd_id": "c1", "line": format!("open \"{name}\""), "frame_seq": 1, "mode": mode}]);
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    let r = command(&mut brain, &mut c, open("Notepad", "dry-run"));
    assert_eq!(r[0]["observed"], json!({"via": "dry-run", "planned": ["open"]}));
    let (mut c, mut brain, h) = session(Mode::Background, true);
    let r = command(&mut brain, &mut c, open("Notepad", "background"));
    assert_eq!(r[0]["error"], json!("off_target_app"));
    let r = command(&mut brain, &mut c, open("fixtureapp.exe", "background"));
    assert_eq!(
        r[0]["error"],
        json!("bad_command: this client cannot open apps or folders yet")
    );
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn open_delegates_to_input_backend_and_gates_opened_app_to_drive_mode() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use freefall_client_core::backend::{Input, OpenOutcome};
    use freefall_client_core::plan::PlannedEvent;

    type OpenCalls = Rc<RefCell<Vec<(String, Mode, Option<TargetBinding>)>>>;

    struct OpeningInput {
        calls: OpenCalls,
    }
    impl Input for OpeningInput {
        fn name(&self) -> &'static str {
            "opening-fake"
        }
        fn post(&mut self, _: &[PlannedEvent], _: Mode, _: Option<TargetBinding>) -> Result<&'static str, String> {
            Ok("noop")
        }
        fn open(
            &mut self,
            target: &str,
            mode: Mode,
            private_target: Option<TargetBinding>,
        ) -> Result<OpenOutcome, String> {
            self.calls.borrow_mut().push((target.to_string(), mode, private_target));
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("app"),
                opened_app: Some("WPS Office".into()),
            })
        }
    }

    let open = |name: &str, mode: &str| json!([{"cmd_id": "c1", "line": format!("open \"{name}\""), "frame_seq": 1, "mode": mode}]);
    let start_opening = |cfg: ClientConfig, calls: OpenCalls, owner: Option<TargetBinding>| {
        let (client_end, brain_end) = mem_pair();
        let (mut b, _) = fakes::backends(owner);
        b.input = Box::new(OpeningInput { calls });
        let mut brain = Brain(brain_end);
        brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
        let mut c = Client::new(cfg, client_end, b);
        c.start(Duration::from_secs(1)).unwrap();
        let _ = brain.expect("session.create");
        (c, brain)
    };

    // Drive full-screen reports `open` and `opened_app`.
    let calls = Rc::new(RefCell::new(Vec::new()));
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    let (mut c, mut brain) = start_opening(cfg, calls.clone(), None);
    let r = command(&mut brain, &mut c, open("WPS Office", "drive"));
    assert_eq!(
        r[0]["observed"],
        json!({"via": "shell", "open": "app", "opened_app": "WPS Office"})
    );
    assert_eq!(calls.borrow().as_slice(), &[("WPS Office".into(), Mode::Drive, None)]);

    // Background + Private passes the bound target, suppresses `opened_app`, and still refuses other apps.
    let calls = Rc::new(RefCell::new(Vec::new()));
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Background;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let (mut c, mut brain) = start_opening(cfg, calls.clone(), Some(APP));
    let denied = command(&mut brain, &mut c, open("OtherApp", "background"));
    assert_eq!(denied[0]["error"], json!("off_target_app"));
    assert!(calls.borrow().is_empty());
    let ok = command(&mut brain, &mut c, open("fixtureapp.exe", "background"));
    assert_eq!(ok[0]["observed"], json!({"via": "shell", "open": "app"}));
    assert_eq!(
        calls.borrow().as_slice(),
        &[("fixtureapp.exe".into(), Mode::Background, Some(APP))]
    );
}

#[test]
fn client_state_never_names_another_app() {
    let (mut c, mut brain, _) = session(Mode::DryRun, true);
    let other = TargetBinding { pid: 7, start_time: 7 };
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(other)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], Value::Null);
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(APP)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], json!("FixtureApp"));
}

const TICK: Duration = Duration::from_millis(10);

fn focus(role: &str, title: &str, context: &str) -> Option<Focus> {
    Some(Focus {
        role: role.into(),
        title: title.into(),
        context: context.into(),
    })
}

#[test]
fn a_backend_that_cannot_tell_the_pointer_sends_no_state() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    *h.focus.borrow_mut() = focus("button", "OK", "");
    c.pump(TICK).unwrap();
    assert!(brain.idle());
}

#[test]
fn an_idle_private_session_reports_the_targets_focus_once_per_change() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    *h.pointer.borrow_mut() = Some(Point { x: 400.0, y: 300.0 });
    *h.frontmost.borrow_mut() = Some(APP);
    *h.focus.borrow_mut() = focus("button", "OK", "Delete report 12? This cannot be undone.");
    c.pump(TICK).unwrap();
    let state = brain.expect("client.state");
    assert_eq!(state["frontmost_app"], json!("FixtureApp"));
    assert_eq!(state["pointer"], json!({"x": 400.0, "y": 300.0}));
    assert_eq!(
        state["ax_focus"],
        json!({"role": "button", "title": "OK", "context": "Delete report 12? This cannot be undone."})
    );
    assert_eq!(*h.focus_reads.borrow(), vec![APP]);
    // Nothing changed, and a pointer that barely moved is not news.
    *h.pointer.borrow_mut() = Some(Point { x: 410.0, y: 305.0 });
    c.pump(TICK).unwrap();
    assert!(brain.idle());
    // Focus moved to a field with no dialog around it: no `context` key.
    *h.focus.borrow_mut() = focus("field", "Name", " ");
    c.pump(TICK).unwrap();
    assert_eq!(
        brain.expect("client.state")["ax_focus"],
        json!({"role": "field", "title": "Name"})
    );
    // Nothing of the target has focus any more: the report says so.
    *h.focus.borrow_mut() = None;
    c.pump(TICK).unwrap();
    assert!(brain.expect("client.state").get("ax_focus").is_none());
}

#[test]
fn a_full_screen_session_reads_no_apps_focus() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    *h.pointer.borrow_mut() = Some(Point { x: 1.0, y: 2.0 });
    *h.frontmost.borrow_mut() = Some(APP);
    *h.focus.borrow_mut() = focus("button", "Send", "");
    c.pump(TICK).unwrap();
    let state = brain.expect("client.state");
    assert!(state.get("ax_focus").is_none(), "{state}");
    assert_eq!(state["frontmost_app"], Value::Null);
    assert!(h.focus_reads.borrow().is_empty());
}

#[test]
fn focus_is_reported_only_some_time_after_the_last_command_and_names_it() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    c.state_lag = Duration::from_millis(150);
    *h.pointer.borrow_mut() = Some(Point { x: 1.0, y: 2.0 });
    *h.focus.borrow_mut() = focus("field", "Search", "");
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c_7", "line": "press tab"}]));
    assert_eq!(r[0]["cmd_id"], json!("c_7"));
    // Too soon: the app may not have moved focus yet, and the brain would
    // not trust a report this close to the command.
    c.pump(TICK).unwrap();
    assert!(brain.idle());
    std::thread::sleep(Duration::from_millis(160));
    c.pump(TICK).unwrap();
    assert_eq!(
        brain.expect("client.state")["ax_focus"],
        json!({"role": "field", "title": "Search", "after_cmd": "c_7"})
    );
}

#[test]
fn a_focus_without_a_role_is_not_reported() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    *h.pointer.borrow_mut() = Some(Point { x: 1.0, y: 2.0 });
    *h.focus.borrow_mut() = focus("", "OK", "");
    c.pump(TICK).unwrap();
    assert!(brain.expect("client.state").get("ax_focus").is_none());
}

#[test]
fn a_wait_holds_back_later_commands_and_the_session_stays_responsive() {
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    let ids = |v: Value| -> Vec<Value> {
        let results = v["results"].as_array().unwrap();
        results.iter().map(|r| r["cmd_id"].clone()).collect()
    };
    let start = Instant::now();
    let line = |id: &str, line: &str| json!({"cmd_id": id, "line": line});
    brain.say(
        "computer.commands",
        json!({"cmds": [line("c1", "say \"a\""), line("c2", "wait 150"), line("c3", "say \"b\"")]}),
    );
    c.pump(T).unwrap();
    assert_eq!(ids(brain.expect("computer.command.results")), ["c1"]);
    // Frames, queries and more commands are handled while it waits.
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    brain.expect("ax.result");
    brain.say("computer.commands", json!({"cmds": [line("c4", "say \"c\"")]}));
    c.pump(T).unwrap();
    assert!(brain.idle(), "c4 keeps its place in the queue");
    while c.results.len() < 4 {
        c.pump(Duration::from_secs(5)).unwrap(); // returns when the wait is over, not after 5 s
    }
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(150) && took < Duration::from_secs(3),
        "{took:?}"
    );
    assert_eq!(ids(brain.expect("computer.command.results")), ["c2", "c3", "c4"]);
}

#[test]
fn stop_cuts_a_wait_short_and_drops_what_follows() {
    let batch = json!({"cmds": [cmd("c1", "hold shift"), cmd("c2", "wait 60"), cmd("c3", "press a")]});
    let (mut c, mut brain, h) = drive_session();
    brain.say("computer.commands", batch.clone());
    c.pump(T).unwrap();
    brain.expect("computer.command.results");
    assert_eq!(c.on_user_event(CLICK).unwrap(), Decision::Interrupt);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": ["c2", "c3"], "released": ["shift"]})
    );
    let refused = brain.expect("computer.command.results")["results"].clone();
    assert_eq!(refused[1]["error"], json!("bad_command: interrupted by the user"));

    // The brain ends the task: nothing is sent back, and Shift comes up.
    brain.say("computer.commands", batch);
    c.pump(T).unwrap();
    brain.expect("computer.command.results");
    brain.say("computer.label.updated", json!({"label": "Paused"}));
    std::thread::sleep(Duration::from_millis(80)); // the wait is over too, but the task ended first
    c.pump(T).unwrap();
    c.pump(Duration::ZERO).unwrap();
    assert!(brain.idle());
    let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    let once = ["key_down shift", "key_up shift"];
    assert_eq!(posted, [once, once].concat(), "never `press a`");
}

#[test]
fn nothing_the_brain_sends_before_session_created_runs() {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(None);
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    let mut brain = Brain(brain_end);
    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "type \"x\"", "seq": 1}]}),
    );
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    assert!(brain.idle(), "no results for commands sent before session.created");
    assert!(handles.posted.borrow().is_empty());
}

#[test]
fn the_owner_token_is_proved_and_never_sent() {
    use freefall_client_core::owner::{OwnerRole, proof};
    let (client_end, brain_end) = mem_pair();
    let (backends, _) = fakes::backends(None);
    let token = "t".repeat(64);
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.owner_token = Some(token.clone());
    let mut brain = Brain(brain_end);
    // A listener on the port that answers without the brain's proof.
    brain.say(
        "session.created",
        json!({"session": "s_1", "brain": "freefall/0.2", "owner_proof": "0".repeat(64)}),
    );
    let mut c = Client::new(cfg, client_end, backends);
    assert!(c.start(Duration::from_secs(1)).is_err());
    let create = brain.expect("session.create");
    assert!(
        !create.to_string().contains(&token),
        "the token itself never crosses the socket"
    );
    let nonce = create["owner_nonce"].as_str().unwrap().to_string();
    assert_eq!(create["owner_proof"], json!(proof(&token, OwnerRole::App, &nonce)));
    assert!(brain.idle(), "nothing else goes to an unverified brain");
}

fn esc_at(t: f64) -> UserEvent {
    UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    }
}

#[test]
fn resume_input_after_escape_twice_keeps_the_session_and_runs_the_next_task() {
    // The macOS client's ClientSession.resumeInput(): the next task clears the
    // stop and the kill switch; the session and its connection stay.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    assert_eq!(c.on_user_event(esc_at(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc_at(1.4)).unwrap(), Decision::KillAll);
    brain.expect("computer.input.nack");
    assert!(c.stopped());
    let refused = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]),
    );
    assert_eq!(refused[0]["error"], json!("bad_command: stopped by the user"));

    c.resume_input();
    assert!(!c.stopped());
    assert_eq!(c.session.as_deref(), Some("s_1"), "same session, no reconnect");
    assert!(c.capture_once().unwrap(), "frames flow again");
    while !brain.idle() {}
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c2", "line": "click 10 10", "frame_seq": 2, "mode": "background"}]),
    );
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert!(!h.posted.borrow().is_empty());
}

#[test]
fn resume_input_forgets_a_half_pressed_escape() {
    let (mut c, mut brain, _h) = session(Mode::Background, true);
    assert_eq!(c.on_user_event(esc_at(1.0)).unwrap(), Decision::Ignore);
    c.resume_input();
    // Without the reset this Esc would be the second within a second.
    assert_eq!(c.on_user_event(esc_at(1.5)).unwrap(), Decision::Ignore);
    assert!(!c.stopped());
    assert!(brain.idle());
}

#[test]
fn send_text_resumes_input_like_the_macos_client() {
    let (mut c, mut brain, _h) = session(Mode::Background, true);
    c.on_user_event(esc_at(1.0)).unwrap();
    assert_eq!(c.on_user_event(esc_at(1.2)).unwrap(), Decision::KillAll);
    brain.expect("computer.input.nack");
    assert!(c.stopped());
    c.send_text("next task").unwrap();
    assert!(!c.stopped());
    assert_eq!(brain.expect("input.text.append")["text"], json!("next task"));
}

#[test]
fn password_fields_are_blacked_out_of_the_frame_by_the_backend() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    *h.secure.borrow_mut() = vec![[40.0, 60.0, 200.0, 24.0]];
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    assert_eq!(*h.masks.borrow(), vec![vec![[40.0, 60.0, 200.0, 24.0]]]);
    assert_eq!(*h.secure_targets.borrow(), vec![None]);
}

#[test]
fn private_mode_passes_the_bound_target_to_secure_fields() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    *h.secure.borrow_mut() = vec![[120.0, 140.0, 160.0, 22.0]];
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    assert_eq!(*h.masks.borrow(), vec![vec![[120.0, 140.0, 160.0, 22.0]]]);
    assert_eq!(*h.secure_targets.borrow(), vec![Some(APP)]);
}

#[test]
fn no_frame_is_sent_while_the_focused_field_cannot_be_checked() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    while !brain.idle() {}
    *h.secure_fail.borrow_mut() = Some("the focused element could not be checked".into());
    assert!(!c.capture_once().unwrap());
    assert!(!c.capture_once().unwrap());
    assert!(brain.idle(), "nothing sent");
    assert_eq!(*h.grabs.borrow(), 0, "nothing captured");
    let held: Vec<_> = c.log.iter().filter(|l| l.starts_with("frame held: ")).collect();
    assert_eq!(held.len(), 1, "said once, not every tick");
    // It can be checked again: frames resume.
    *h.secure_fail.borrow_mut() = None;
    assert!(c.capture_once().unwrap());
}

#[test]
fn post_input_frame_captured_during_command_settle_counts_as_after_at() {
    use freefall_client_core::backend::{Capture, Frame as BackendFrame, Input};
    use freefall_client_core::plan::PlannedEvent;
    use freefall_client_core::privacy::{CapturePlan, TargetBinding, WindowInfo};
    use freefall_client_core::protocol::DisplayInfo;
    use std::cell::Cell;
    use std::rc::Rc;

    // Simulate a command whose OS input causes a repaint mid-command before a
    // trailing readback/settle sleep returns (like Windows Drive typing UIA
    // readback or `open` window settle): `captured` of that repaint must stay
    // strictly after `CommandResult.at`.
    let repaint_at = Rc::new(Cell::new(None::<Instant>));

    struct SlowOpenInput {
        repaint_at: Rc<Cell<Option<Instant>>>,
    }
    impl Input for SlowOpenInput {
        fn name(&self) -> &'static str {
            "slow-open"
        }
        fn post(&mut self, _: &[PlannedEvent], _: Mode, _: Option<TargetBinding>) -> Result<&'static str, String> {
            Ok("noop")
        }
        fn held(&self) -> Vec<String> {
            Vec::new()
        }
        fn release_all(&mut self) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
        fn open(
            &mut self,
            _: &str,
            _: Mode,
            _: Option<TargetBinding>,
        ) -> Result<freefall_client_core::backend::OpenOutcome, String> {
            std::thread::sleep(Duration::from_millis(8));
            self.repaint_at.set(Some(Instant::now()));
            std::thread::sleep(Duration::from_millis(12));
            Ok(freefall_client_core::backend::OpenOutcome {
                via: "noop",
                kind: Some("app"),
                opened_app: None,
            })
        }
    }

    struct BufferedCapture {
        inner: fakes::FakeCapture,
        repaint_at: Rc<Cell<Option<Instant>>>,
    }
    impl Capture for BufferedCapture {
        fn displays(&self) -> Vec<DisplayInfo> {
            self.inner.displays()
        }
        fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
            self.inner.display_bounds(display)
        }
        fn windows(&self) -> Vec<WindowInfo> {
            self.inner.windows()
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<BackendFrame, String> {
            let mut f = self.inner.grab(display, plan)?;
            f.captured_at = self.repaint_at.get();
            Ok(f)
        }
    }

    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_slow", "brain": "freefall/0.2"}));
    let (mut backends, _) = fakes::backends(None);
    backends.capture = Box::new(BufferedCapture {
        inner: fakes::FakeCapture::default(),
        repaint_at: repaint_at.clone(),
    });
    backends.input = Box::new(SlowOpenInput {
        repaint_at: repaint_at.clone(),
    });
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");

    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c_open", "line": "open \"Edge\"", "frame_seq": 1, "mode": "drive"}]}),
    );
    c.pump(T).unwrap();
    let results = brain.expect("computer.command.results");
    let open_at = results["results"][0]["at"].as_f64().unwrap();
    assert_eq!(c.take_actions(), 1);

    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let captured = brain.expect("media.frame.meta")["captured"].as_f64().unwrap();
    assert!(
        captured > open_at,
        "repaint during command ({captured}) must stay strictly after command at ({open_at})"
    );
}

#[test]
fn full_screen_drive_checks_frame_layout_and_refuses_stale_target() {
    let (client_end, brain_end) = mem_pair();
    let (backends, h) = fakes::backends(None);
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");

    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    assert_eq!(*h.frame_sents.borrow(), vec![(1, 1)]);

    // Fresh frame passes check_frame and posts.
    let ok = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 100 100", "frame_seq": 1, "mode": "drive"}]),
    );
    assert_eq!(ok[0]["ok"], json!(true));
    assert_eq!(*h.frame_checks.borrow(), vec![1]);
    assert!(!h.posted.borrow().is_empty());

    // Stale frame fails closed with stale_target and posts nothing.
    h.posted.borrow_mut().clear();
    h.stale_frames.borrow_mut().push(1);
    let stale = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c2", "line": "click 100 100", "frame_seq": 1, "mode": "drive"}]),
    );
    assert_eq!(stale[0]["ok"], json!(false));
    assert_eq!(stale[0]["error"], json!("stale_target"));
    assert!(h.posted.borrow().is_empty(), "stale click must not be posted");

    // Private/Background sessions stay bound to their target and skip frame layout checks.
    let (mut bg, mut bg_brain, bg_h) = session(Mode::Background, true);
    assert!(bg.capture_once().unwrap());
    while !bg_brain.idle() {}
    assert!(bg_h.frame_sents.borrow().is_empty());
    assert!(bg_h.frame_checks.borrow().is_empty());
}
