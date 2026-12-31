//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends, TypedCheck};
use crate::draw::{self, DrawSpec};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::offthread::{INTERRUPTED, NOT_ANSWERING};
use crate::owner::{self, OwnerRole};
use crate::plan::{self, Mapping};
use crate::privacy::{self, AxNode, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, PointerRule, UserEvent};
use crate::transport::{Incoming, Transport};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.1".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// `confirmations` in session.create: `Some(false)` turns off confirmation prompts.
    pub confirmations: Option<bool>,
    /// `app_notes` in session.create: `Some(false)` suppresses per-app notes.
    pub app_notes: Option<bool>,
    /// Extra capabilities advertised in session.create (e.g. "live", "voice.out", "draw", "draw.visible").
    pub extra_capabilities: Vec<String>,
    /// Pointer takeover tolerance for Drive and Dry-run (Background keeps Standard).
    pub pointer_rule: PointerRule,
    /// Let user mouse/keyboard input interrupt a running Drive or Dry-run task
    /// (Background and Guide never stop on user input; Esc twice always stops).
    pub interrupt_on_input: bool,
    /// The owner token of the brain this app started (core/src/owner.rs):
    /// proved, never sent, in session.create, and the brain must prove it
    /// back in session.created before anything else leaves the client.
    /// None for a brain the user started: its own settings decide.
    pub owner_token: Option<String>,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            confirmations: None,
            app_notes: None,
            extra_capabilities: Vec::new(),
            pointer_rule: PointerRule::Standard,
            interrupt_on_input: true,
            owner_token: None,
            platform: platform_of(client_name).map(str::to_string),
        }
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

/// Receives `MediaKind::VoiceOut` binary frames (24 kHz mono PCM16LE) from the brain.
pub type VoiceOutHandler = Box<dyn FnMut(f64, u32, &[u8])>;

/// One resolved draw command handed to the client's overlay.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum DrawAction {
    Draw {
        spec: DrawSpec,
        mapping: Option<Mapping>,
        /// Global coordinates `[x, y, w, h]` when the command targeted `#N`.
        element_rect: Option<[f64; 4]>,
        display: u32,
    },
    Clear,
}

/// Handles `Line::Draw` and `Line::ClearInk` for the overlay.
pub type DrawHandler = Box<dyn FnMut(DrawAction) -> Result<(), String>>;

/// Resolved screen point a command acts on (global points), for companion
/// flight and click ripple visual feedback across Drive, Background and Dry-run.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerHint {
    pub cmd_id: String,
    pub x: f64,
    pub y: f64,
    /// True when the command clicks, presses, or starts a drag at `(x, y)`.
    pub click: bool,
}

/// Receives pointer targets right before commands execute.
pub type PointerHandler = Box<dyn FnMut(PointerHint)>;

/// Another program answered on the brain's port without the owner proof.
pub const UNVERIFIED_BRAIN: &str = "Another program is answering on the brain's port and could not prove it is the brain Freefall started. Nothing was sent to it.";
/// The brain closed the socket before session.created (a brain started
/// with an owner token refuses any session without the proof).
pub const BRAIN_REFUSED: &str = "The brain closed the connection before the session started.";

// Keep 256 recent frame mappings (~10 KB) so slow LLM turns or blinking editor
// carets do not evict a valid frame_seq before a coordinate command arrives (#2741).
// In full-screen Drive mode, Input::check_frame verifies the window/control under
// each pointer point before posting.
pub const KEEP_FRAMES: usize = 256;
/// How long after a command ran before `client.state` goes out again. The
/// brain only trusts a focus report that arrives this long after a line that
/// may have moved focus (its FOCUS_REPORT_LAG_S), and the app needs the time
/// to move focus anyway.
pub const STATE_LAG: Duration = Duration::from_millis(1200);
/// The pointer is compared this coarsely, to keep traffic low (as on macOS).
const POINTER_STEP: f64 = 50.0;
const KEEP_TABLES: usize = 8;

/// One element table entry paired with its enclosing dialog identity (if any),
/// retained client-side to reject stale element commands across dialog swaps (#2609).
type TableEntry = (AxElement, Option<String>);

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    background_actions: u8,
    actions: u8,
    seq: u32,
    audio_seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<TableEntry>)>,
    last_table: Option<(Vec<TableEntry>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    /// Interactive confirmation waiting for the user (`ConfirmPolicy::Ask`).
    pending_confirm: Option<ConfirmRequest>,
    stopped: bool,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    /// The last command that ran, and when: `ax_focus.after_cmd`.
    last_ran: Option<(String, Instant)>,
    /// The last `client.state` sent, its pointer rounded to POINTER_STEP.
    last_state: Option<ClientState>,
    /// See [`STATE_LAG`]; tests shorten it.
    pub state_lag: Duration,
    on_voice_out: Option<VoiceOutHandler>,
    on_draw: Option<DrawHandler>,
    on_pointer: Option<PointerHandler>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
}

/// Attach the read-back result of a typed text line to `observed`:
/// `verified: true` when a fresh read showed the typed text, `verified: false`
/// with `unverified: <reason>` when the text went out but nothing showed that
/// it arrived, and unchanged when no check applies (public #3454).
fn typed_observed(mut observed: Value, check: Option<TypedCheck>) -> Value {
    match check {
        Some(TypedCheck::Verified) => observed["verified"] = json!(true),
        Some(TypedCheck::Unverified(why)) => {
            observed["verified"] = json!(false);
            observed["unverified"] = json!(why);
        }
        None => {}
    }
    observed
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        let arbiter = InputArbiter::with_rule(cfg.pointer_rule.effective(cfg.mode));
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            background_actions: 0,
            actions: 0,
            seq: 0,
            audio_seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter,
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            pending_confirm: None,
            stopped: false,
            monitor: None,
            last_ran: None,
            last_state: None,
            state_lag: STATE_LAG,
            on_voice_out: None,
            on_draw: None,
            on_pointer: None,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
        }
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Why everything stopped: Esc pressed twice, or the input monitor stopped.
    pub fn stop_reason(&self) -> Option<&str> {
        self.arbiter.kill.reason()
    }

    fn record_action(&mut self) {
        if !self.cfg.mode.posts_nothing() {
            self.actions = self.actions.saturating_add(1);
        }
        if self.cfg.mode == Mode::Background {
            self.background_actions = self.background_actions.saturating_add(1);
        }
    }

    /// Successful Background actions in the batch, including those before a refusal (#549).
    pub(crate) fn take_background_actions(&mut self) -> u8 {
        std::mem::take(&mut self.background_actions)
    }

    /// Successful acting commands (Drive or Background) since the last read,
    /// used by GUI workers to schedule a prompt post-action repaint frame.
    pub fn take_actions(&mut self) -> u8 {
        std::mem::take(&mut self.actions)
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec![CAPABILITIES[0].to_string(), CAPABILITIES[2].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables need a bound target
        }
        for cap in &self.cfg.extra_capabilities {
            if !capabilities.contains(cap) {
                capabilities.push(cap.clone());
            }
        }
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if self.cfg.platform.as_deref() == Some("windows")
            && let CaptureScope::Private { display, .. } = self.cfg.scope
            && let Some(index) = displays.iter().position(|d| d.id == display)
        {
            displays[..=index].rotate_right(1);
        }
        let capture = Some(if target_app.is_some() { "app" } else { "screen" }.into());
        let create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            capture,
            confirmations: self.cfg.confirmations,
            platform: self.cfg.platform.clone(),
            app_notes: self.cfg.app_notes,
            owner_nonce: None,
            owner_proof: None,
        };
        let mut create = create;
        let mut expected = None;
        if let Some(token) = self.cfg.owner_token.clone() {
            // Prove the token without sending it, and ask the brain to prove it too.
            let nonce = owner::random_hex()?;
            create.owner_proof = Some(owner::proof(&token, OwnerRole::App, &nonce));
            expected = Some(owner::proof(&token, OwnerRole::Brain, &nonce));
            create.owner_nonce = Some(nonce);
        }
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        // Until session.created (and, for the app's own brain, its proof)
        // nothing the brain sends runs: no command, AX query or confirmation.
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let text = match self.t.recv(left)? {
                None | Some(Incoming::Binary(_)) => continue,
                Some(Incoming::Closed) => return Err(BRAIN_REFUSED.into()),
                Some(Incoming::Text(t)) => t,
            };
            let Ok(BrainEvent::SessionCreated(c)) = BrainEvent::parse(&text) else {
                continue;
            };
            if let Some(want) = &expected
                && !c
                    .owner_proof
                    .as_deref()
                    .is_some_and(|got| owner::proofs_match(got, want))
            {
                self.log
                    .push("brain did not prove it is the one this app started; closing".into());
                return Err(UNVERIFIED_BRAIN.into());
            }
            self.handle(&BrainEvent::SessionCreated(c.clone()))?;
            return Ok(c);
        }
        Err("no session.created from the brain".into())
    }

    /// A new task from the user: input resumes first, as in the macOS client.
    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_text_ex(text, false)
    }

    pub fn send_text_ex(&mut self, text: &str, replay: bool) -> Result<(), String> {
        self.resume_input();
        let payload = InputTextAppend {
            text: text.to_string(),
            replay: replay.then_some(true),
            routine_only: None,
        };
        self.send(ev::INPUT_TEXT_APPEND, &payload)
    }

    /// Lift the stop that Esc twice set, on the user's next request (a task,
    /// push to talk, Live). The session and its connection stay; a half-pressed
    /// Esc is forgotten. Same as ClientSession.resumeInput() on macOS.
    pub fn resume_input(&mut self) {
        self.stopped = false;
        self.arbiter.kill.reset();
    }

    pub fn send_audio(&mut self, pcm: &[u8]) -> Result<(), String> {
        self.audio_seq = self.audio_seq.wrapping_add(1);
        self.t
            .send_binary(media::encode(MediaKind::AudioIn, self.now(), self.audio_seq, pcm))
    }

    pub fn send_audio_end(&mut self) -> Result<(), String> {
        self.send(ev::INPUT_AUDIO_END, &Empty {})
    }

    pub fn send_live_start(&mut self, provider: Option<String>, speak: Option<bool>) -> Result<(), String> {
        self.send(ev::LIVE_START, &LiveStart { provider, speak })
    }

    pub fn send_live_stop(&mut self) -> Result<(), String> {
        self.send(ev::LIVE_STOP, &Empty {})
    }

    pub fn send_memory(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::MEMORY_SET, &MemorySet { text: text.to_string() })
    }

    pub fn send_answer_insert(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::ANSWER_INSERT, &AnswerInsert { text: text.to_string() })
    }

    pub fn send_draw_event(&mut self, event: &DrawEvent) -> Result<(), String> {
        self.send(ev::DRAW_EVENT, event)
    }

    pub fn pending_confirm(&self) -> Option<&ConfirmRequest> {
        self.pending_confirm.as_ref()
    }

    /// Answer a pending interactive confirmation (`ConfirmPolicy::Ask`).
    /// Ignores stale/duplicate replies whose `confirm_id` does not match the
    /// currently pending request.
    pub fn reply_confirm(&mut self, confirm_id: &str, approved: bool) -> Result<(), String> {
        let matches = self
            .pending_confirm
            .as_ref()
            .is_some_and(|p| p.confirm_id == confirm_id);
        if !matches {
            return Ok(());
        }
        self.pending_confirm = None;
        let allow = approved && !self.stopped;
        self.log.push(format!("confirm {:?}: {}", allow, confirm_id));
        self.send(
            ev::CONFIRM_REPLY,
            &ConfirmReply {
                confirm_id: confirm_id.to_string(),
                approved: allow,
            },
        )
    }

    /// Fail-closed: deny any pending interactive confirmation immediately.
    pub fn deny_pending_confirm(&mut self) {
        if let Some(p) = self.pending_confirm.take() {
            self.log.push(format!("confirm false (cancelled): {}", p.confirm_id));
            let _ = self.send(
                ev::CONFIRM_REPLY,
                &ConfirmReply {
                    confirm_id: p.confirm_id,
                    approved: false,
                },
            );
        }
    }

    pub fn set_voice_out(&mut self, handler: VoiceOutHandler) {
        self.on_voice_out = Some(handler);
    }

    pub fn set_draw_handler(&mut self, handler: DrawHandler) {
        self.on_draw = Some(handler);
    }

    pub fn set_pointer_handler(&mut self, handler: PointerHandler) {
        self.on_pointer = Some(handler);
    }

    /// Frame mapping for `seq`, or the latest frame mapping if `seq` is `None`.
    pub fn mapping_for(&self, seq: Option<u32>) -> Option<Mapping> {
        match seq {
            Some(s) => self.frames.iter().find(|(id, _)| *id == s).map(|(_, m)| *m),
            None => self.frames.back().map(|(_, m)| *m),
        }
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let mut plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        // Password fields are blacked out of the frame. When the backend
        // cannot tell whether the focused element is one, no frame is sent.
        let bound = self.cfg.scope.binding();
        self.watch();
        match self.b.ax.secure_fields(bound) {
            Ok(rects) => plan.mask = rects,
            Err(why) => {
                let line = format!("frame held: {why}");
                if self.log.last() != Some(&line) {
                    self.log.push(line);
                }
                return Ok(false);
            }
        }
        // Synchronous backends capture at `before_grab`; buffered backends
        // (WGC, DXGI, PipeWire) carry the instant their pixels were acquired so
        // a frame already queued before an input never claims to follow it (#1733).
        let before_grab = self.now();
        let frame = self.b.capture.grab(display, &plan)?;
        let after_grab = self.now();
        let captured = match frame.captured_at {
            Some(at) => at
                .checked_duration_since(self.started)
                .map_or(0.0, |d| d.as_secs_f64())
                .min(after_grab),
            None => before_grab,
        };
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t
            .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
            captured: Some(captured),
        };
        self.send(ev::FRAME_META, &meta)?;
        self.frames.push_back((
            seq,
            Mapping {
                region: plan.region,
                frame: size,
            },
        ));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if self.checks_frame_layout() {
            let oldest = self.frames.front().map_or(seq, |(s, _)| *s);
            self.b.input.frame_sent(seq, oldest);
        }
        if let Some(target) = self.binding() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    /// The target's controls. One that hangs, or a wait the user cut short,
    /// has none for now; the run goes on, or the stop comes next.
    fn read_tree(&mut self, target: TargetBinding, region: [f64; 4], size: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.watch();
        match self.b.ax.tree(target, region, size) {
            Err(e) if e == INTERRUPTED || e == NOT_ANSWERING => {
                self.log.push(e);
                Ok(Vec::new())
            }
            read => read,
        }
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.read_tree(target, region, size)?;
        let (entries, truncated) = privacy::element_table_with_dialogs(&tree, target, size);
        if self.last_table.as_ref() == Some(&(entries.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        let elements: Vec<AxElement> = entries.iter().map(|(e, _)| e.clone()).collect();
        self.tables.push_back((table.clone(), entries.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((entries, size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        let text = match self.t.recv(timeout)? {
            // Only when nothing has arrived: a stop already sent comes first.
            None => {
                self.run_queue()?;
                self.publish_state()?;
                return Ok(None);
            }
            Some(Incoming::Binary(bytes)) => {
                if let Ok((MediaKind::VoiceOut, ts, seq, payload)) = media::decode(&bytes)
                    && let Some(cb) = self.on_voice_out.as_mut()
                {
                    cb(ts, seq, payload);
                }
                self.run_queue()?;
                return Ok(None);
            }
            Some(Incoming::Closed) => return Err("brain closed the session".into()),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        if !self.queue.is_empty() {
            self.run_queue()?;
        }
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => {
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS, what is left never runs and
                    // nothing stays held; the brain forgets its holds here too.
                    self.queue.clear();
                    self.wake = None;
                    self.pending_confirm = None;
                    self.release_input();
                }
                self.labels.push(l.label.clone());
            }
            BrainEvent::Say(s) => self.said.push(s.text.clone()),
            BrainEvent::Error(e) => self.log.push(format!("brain error {}: {}", e.code, e.message)),
            BrainEvent::Commands(c) => {
                self.queue.extend(c.cmds.iter().cloned());
                self.run_queue()?;
            }
            BrainEvent::ConfirmRequest(r) => {
                if self.cfg.confirm == ConfirmPolicy::Ask && !self.stopped {
                    self.deny_pending_confirm();
                    self.log.push(format!("confirm ask: {}", r.summary));
                    self.pending_confirm = Some(r.clone());
                } else {
                    let approved = self.cfg.confirm == ConfirmPolicy::Approve && !self.stopped;
                    self.log.push(format!("confirm {:?}: {}", approved, r.summary));
                    self.send(
                        ev::CONFIRM_REPLY,
                        &ConfirmReply {
                            confirm_id: r.confirm_id.clone(),
                            approved,
                        },
                    )?;
                }
            }
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.read_tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            BrainEvent::SafetyStarted(_)
            | BrainEvent::SafetyFinished(_)
            | BrainEvent::InkDraw(_)
            | BrainEvent::ClockReport(_)
            | BrainEvent::LiveState(_)
            | BrainEvent::LiveTranscript(_)
            | BrainEvent::LiveActivity(_)
            | BrainEvent::TaskUpdated(_)
            | BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// Run queued commands up to a `wait` that is not over, and send their
    /// results. It never sleeps: frames, queries and stop go on meanwhile.
    fn run_queue(&mut self) -> Result<(), String> {
        while let Some(c) = self.queue.front().cloned() {
            // The user moves first: a takeover or Esc twice since the last
            // command NACKs the rest, which then never run.
            self.watch();
            if self.poll_user()? != Decision::Ignore {
                break;
            }
            if let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let now = Instant::now();
                if now < *self.wake.get_or_insert(now + Duration::from_millis(ms)) {
                    break;
                }
                self.wake = None;
            }
            let result = self.execute(&c);
            // Cut short: the command is still queued, so the NACK covers it.
            if result.error.as_deref() == Some(INTERRUPTED) && self.poll_user()? != Decision::Ignore {
                break;
            }
            self.last_ran = Some((c.cmd_id.clone(), Instant::now()));
            self.finished.push(result);
            self.queue.pop_front();
        }
        self.send_results()
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        let results = std::mem::take(&mut self.finished);
        self.results.extend(results.iter().cloned());
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        // Stamp `at` when the command begins executing rather than after `run()`
        // finishes: input is posted during `run()`, while post-input checks
        // (Drive typing UIA readback, `open` window settle) run afterwards.
        // Recording `at` afterwards made buffered capture frames that already
        // showed the input's repaint appear earlier than `at`, causing brain
        // `_settle()` to falsely report "No visible screen change".
        let at = self.now();
        let outcome = self.run(c);
        match outcome {
            Ok(observed) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: true,
                at,
                error: None,
                observed: Some(observed),
            },
            Err(error) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: false,
                at,
                error: Some(error),
                observed: None,
            },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if matches!(line, Line::ClearInk) {
            return if let Some(handler) = self.on_draw.as_mut() {
                handler(DrawAction::Clear)?;
                Ok(json!({ "via": "overlay" }))
            } else {
                Ok(json!({ "via": "noop" }))
            };
        }
        if let Line::Draw(spec) = line {
            return self.run_draw(c, spec);
        }
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target);
        }
        if let Line::Copy { .. } = &line {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["copy"] }));
            }
            let img = c.image.as_ref().ok_or("bad_command: copy needs image")?;
            let via = self.b.input.copy_png(&img.png)?;
            return Ok(json!({ "via": via }));
        }
        let (mapped_seq, events) = if plan::needs_mapping(&line) {
            let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
            let mapping = self
                .frames
                .iter()
                .find(|(s, _)| *s == seq)
                .map(|(_, m)| *m)
                .ok_or("no_frame_mapping")?;
            (Some(seq), plan::plan(&line, &mapping)?)
        } else {
            (None, plan::plan_unmapped(&line)?)
        };
        let click = events.iter().any(|e| matches!(e, plan::PlannedEvent::MouseDown { .. }));
        let first_move = events.iter().find_map(|e| match *e {
            plan::PlannedEvent::MouseMove { x, y } => Some((x, y)),
            _ => None,
        });
        let last_move = events.iter().rev().find_map(|e| match *e {
            plan::PlannedEvent::MouseMove { x, y } => Some((x, y)),
            _ => None,
        });
        if let (Some((x, y)), Some(cb)) = (first_move, self.on_pointer.as_mut()) {
            cb(PointerHint {
                cmd_id: c.cmd_id.clone(),
                x,
                y,
                click,
            });
        }
        if self.cfg.mode == Mode::DryRun {
            if let (Some((x, y)), Some(cb)) = (last_move.filter(|m| Some(*m) != first_move), self.on_pointer.as_mut()) {
                cb(PointerHint {
                    cmd_id: c.cmd_id.clone(),
                    x,
                    y,
                    click: false,
                });
            }
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        if let Some(seq) = mapped_seq
            && self.checks_frame_layout()
        {
            // Full-screen Drive: verify window/control under each point before posting (#2741).
            self.b.input.check_frame(seq, &events)?;
        }
        match self.b.input.post(&events, self.cfg.mode, target) {
            Ok(via) => {
                if let (Some((x, y)), Some(cb)) =
                    (last_move.filter(|m| Some(*m) != first_move), self.on_pointer.as_mut())
                {
                    cb(PointerHint {
                        cmd_id: c.cmd_id.clone(),
                        x,
                        y,
                        click: false,
                    });
                }
                if !matches!(
                    line,
                    Line::Move { .. } | Line::Release { .. } | Line::Scroll { dx: 0, dy: 0, .. }
                ) {
                    self.record_action();
                }
                Ok(typed_observed(json!({ "via": via }), self.b.input.take_typed_check()))
            }
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                Err(e)
            }
        }
    }

    /// Full-screen Drive mode: pointer input lands on whatever window is
    /// under the point, not on a bound target (#2741).
    fn checks_frame_layout(&self) -> bool {
        self.cfg.mode == Mode::Drive && self.binding().is_none()
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release(true)
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
    }

    /// Whether the user's mouse and keyboard interrupt the agent now.
    fn can_take_over(&self) -> bool {
        let interrupts = self.cfg.interrupt_on_input && !matches!(self.cfg.mode, Mode::Background | Mode::Guide);
        interrupts && (!self.queue.is_empty() || !self.b.input.held().is_empty())
    }

    /// Before a round of reads: what the user does from now on cuts it short.
    fn watch(&mut self) {
        let takeover = self.can_take_over();
        self.b.ax.watch(takeover);
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (`Notepad` is `notepad.exe`). Dry-run plans it; live modes
    /// delegate to the input backend (Background never steals focus; Private
    /// stays on the bound app).
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        let private_target = match &self.cfg.scope {
            CaptureScope::Private {
                name: target, binding, ..
            } => {
                if app(name) != app(target) {
                    return Err("off_target_app".into());
                }
                Some(*binding)
            }
            CaptureScope::FullScreen { .. } => None,
        };
        if self.cfg.mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        let outcome = self.b.input.open(name, self.cfg.mode, private_target)?;
        self.record_action();
        let mut obs = json!({ "via": outcome.via });
        if let Some(kind) = outcome.kind {
            obs["open"] = json!(kind);
        }
        if self.cfg.mode == Mode::Drive
            && let Some(opened_app) = outcome.opened_app
        {
            obs["opened_app"] = json!(opened_app);
        }
        Ok(obs)
    }

    /// Execute a drawing overlay command in any mode (never posts input).
    fn run_draw(&mut self, c: &WireCommand, spec: DrawSpec) -> Result<Value, String> {
        let mapping = self.mapping_for(c.frame_seq.or(c.seq));
        if spec.element.is_none() && !spec.nums.is_empty() {
            let m = mapping.ok_or("no_frame_mapping")?;
            draw::check_bounds(&spec, m.frame[0] as i64, m.frame[1] as i64).map_err(|e| format!("bad_command: {e}"))?;
        }
        let element_rect = if let Some(n) = spec.element {
            let r = c.element.as_ref().ok_or("bad_command: element draw without a table")?;
            if n != r.n {
                return Err("bad_command: element id differs from the table reference".into());
            }
            let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
            let (el, _) = table.iter().find(|(e, _)| e.n == Some(n)).ok_or("stale_target")?;
            let m = mapping.ok_or("no_frame_mapping")?;
            let sx = m.region[2] / m.frame[0].max(1) as f64;
            let sy = m.region[3] / m.frame[1].max(1) as f64;
            Some([
                m.region[0] + el.x as f64 * sx,
                m.region[1] + el.y as f64 * sy,
                (el.w.max(1) as f64) * sx,
                (el.h.max(1) as f64) * sy,
            ])
        } else {
            None
        };
        let display = self.cfg.scope.display();
        if let Some(handler) = self.on_draw.as_mut() {
            handler(DrawAction::Draw {
                spec,
                mapping,
                element_rect,
                display,
            })?;
            Ok(json!({ "via": "overlay" }))
        } else {
            Ok(json!({ "via": "noop" }))
        }
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let (el, el_dialog) = table
            .iter()
            .find(|(e, _)| e.n == Some(n))
            .cloned()
            .ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table_with_dialogs(&tree, target, m.frame);
        let same = |(e, _): &(AxElement, Option<String>)| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let (current, current_dialog) = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        // An OK button can keep its name and bounds while the question or layer changes (#2609).
        if current_dialog != el_dialog || current.layer != el.layer {
            return Err("stale_target".into());
        }
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // Background mode must not steal foreground focus (#747 / #753): a Focus
        // action (or Press on a text field, which focuses) is refused
        // recoverably so the planner can use coordinates or ask for Drive.
        // Windows only: Linux Background legitimately acts through
        // focus/GrabFocus, and macOS has its own handling. (Dry-run below
        // still plans without posting.)
        if self.cfg.platform.as_deref() == Some("windows")
            && self.cfg.mode == Mode::Background
            && (matches!(action, AxAction::Focus)
                || (matches!(action, AxAction::Press)
                    && matches!(current.role.as_str(), "field" | "textarea" | "combobox" | "document")))
        {
            return Err(
                "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                    .into(),
            );
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if let Some(cb) = self.on_pointer.as_mut() {
            let sx = m.region[2] / m.frame[0].max(1) as f64;
            let sy = m.region[3] / m.frame[1].max(1) as f64;
            let x = m.region[0] + (current.x as f64 + current.w.max(1) as f64 * 0.5) * sx;
            let y = m.region[1] + (current.y as f64 + current.h.max(1) as f64 * 0.5) * sy;
            cb(PointerHint {
                cmd_id: c.cmd_id.clone(),
                x,
                y,
                click: matches!(action, AxAction::Press),
            });
        }
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let via = self.b.ax.act(target, &current, &action)?;
        self.record_action();
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background or
    /// guide mode (the user keeps working elsewhere there). Esc twice applies
    /// in every mode. Both let go of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        // The Windows preview never moves the pointer. Incidental motion
        // should not cancel its queue. Clicks, scrolls and keys still can.
        if self.cfg.mode == Mode::DryRun
            && self.cfg.platform.as_deref() == Some("windows")
            && matches!(
                e.kind,
                safety::UserEventKind::MouseMove | safety::UserEventKind::MouseMoveAt { .. }
            )
        {
            return Ok(Decision::Ignore);
        }
        let busy = self.can_take_over();
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => NackScope::UserInput,
            Decision::KillAll => {
                self.stopped = true;
                self.deny_pending_confirm();
                NackScope::Escape
            }
        };
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        let at = self.now();
        self.finished.extend(cmd_ids.iter().map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some("bad_command: interrupted by the user".into()),
            observed: None,
        }));
        let nack = InputNack {
            scope,
            cmd_ids,
            released,
        };
        self.send(ev::INPUT_NACK, &nack)?;
        self.send_results()?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        let state = self.state(held, pointer, frontmost, None);
        self.send(ev::CLIENT_STATE, &state)
    }

    fn state(
        &self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
        ax_focus: Option<AxFocus>,
    ) -> ClientState {
        ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            ax_focus,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        }
    }

    /// Send `client.state` when it changed: held keys, the pointer, whether
    /// the target is in front and, in Private mode, the focused element of
    /// the bound target (what Space or Return would press, for the brain's
    /// safety gate). Without a bound target no app's focus is read, as for
    /// element tables.
    ///
    /// Nothing goes out while commands are queued, for [`STATE_LAG`] after
    /// the last one ran, or from a backend that cannot tell where the
    /// pointer is. A report without `ax_focus` tells the brain nothing is
    /// focused, so the brain asks before Space or Return as it does today.
    pub fn publish_state(&mut self) -> Result<(), String> {
        if self.session.is_none() || self.stopped || !self.queue.is_empty() {
            return Ok(());
        }
        if self
            .last_ran
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() < self.state_lag)
        {
            return Ok(());
        }
        let Some(pointer) = self.b.input.pointer() else {
            return Ok(());
        };
        let after_cmd = self.last_ran.as_ref().map(|(id, _)| id.clone());
        let ax_focus = self
            .binding()
            .and_then(|target| {
                self.watch();
                self.b.ax.focus(target)
            })
            .filter(|f| !f.role.is_empty())
            .map(|f| AxFocus {
                role: f.role,
                title: f.title,
                context: (!f.context.trim().is_empty()).then_some(f.context),
                after_cmd,
            });
        let state = self.state(self.b.input.held(), pointer, self.b.probe.frontmost(), ax_focus);
        let mut coarse = state.clone();
        coarse.pointer = Point {
            x: (pointer.x / POINTER_STEP).round() * POINTER_STEP,
            y: (pointer.y / POINTER_STEP).round() * POINTER_STEP,
        };
        if self.last_state.as_ref() == Some(&coarse) {
            return Ok(());
        }
        self.last_state = Some(coarse);
        self.send(ev::CLIENT_STATE, &state)
    }

    /// Convenience wrapper that reads `self.b.input.held()` and sends `client.state`.
    pub fn send_current_state(&mut self, pointer: Point, frontmost: Option<TargetBinding>) -> Result<(), String> {
        let held = self.b.input.held();
        self.send_state(held, pointer, frontmost)
    }
}

/// Exit, an error or a panic: never leave a key, button, or confirmation dangling.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        self.deny_pending_confirm();
        let _ = self.release_input();
    }
}

#[cfg(test)]
mod typed_observed_tests {
    use serde_json::json;

    use super::{TypedCheck, typed_observed};

    #[test]
    fn typed_observed_attaches_verified_and_unverified_codes() {
        let base = || json!({ "via": "pid-events" });
        assert_eq!(typed_observed(base(), None), json!({ "via": "pid-events" }));
        assert_eq!(
            typed_observed(base(), Some(TypedCheck::Verified)),
            json!({ "via": "pid-events", "verified": true })
        );
        assert_eq!(
            typed_observed(base(), Some(TypedCheck::Unverified("read_failed"))),
            json!({ "via": "pid-events", "verified": false, "unverified": "read_failed" })
        );
    }
}
