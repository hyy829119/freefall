//! Session worker for the Windows app: runs one task or a persistent
//! interactive session (supporting confirmations, voice hold-to-talk, Live
//! mode, answer insert, memory sync, and on-screen drawings) and reports every
//! step as a [`SessionEvent`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use freefall_client_core::backend::Backends;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::{BrainEvent, DrawEvent, Point};
use freefall_client_core::safety::ConfirmPolicy;
use freefall_client_core::session::{Client, ClientConfig, DrawAction, PointerHint, UserMonitor, VoiceOutHandler};
use freefall_client_core::transport::Transport;

/// Reads the live pointer position and frontmost app binding for `client.state`.
pub type StateProbe = Box<dyn FnMut() -> (Point, Option<TargetBinding>) + Send>;

use super::model::{SessionEvent, StepClocks};
use crate::hooks;

/// How long a task may run before the app gives up on it.
pub const TASK_SECONDS: u64 = 180;

/// Allow one repaint at the 4 fps cadence after an acting command (#549),
/// matching `clients/core/src/runner.rs` so the brain sees post-action pixels
/// promptly instead of waiting up to 1 second (or capturing mid-paint).
const REPAINT: Duration = Duration::from_millis(250);
const FRAME_PERIOD: Duration = Duration::from_secs(1);

/// Post-action repaint settle delay derived from Settings > General > Speed
/// (`0.0` Careful -> 500 ms, `0.5` Balanced -> 250 ms, `1.0` Fast -> 120 ms).
pub fn repaint_for_speed(speed: f32) -> Duration {
    if !speed.is_finite() {
        return REPAINT;
    }
    if speed <= 0.25 {
        Duration::from_millis(500)
    } else if speed >= 0.75 {
        Duration::from_millis(120)
    } else {
        REPAINT
    }
}

/// Next capture deadline given the last capture time, the regular periodic
/// refresh deadline, and an optional post-action repaint deadline.
/// Coalesces bursts, lets a regular capture yield by at most one repaint so an
/// action gets time to paint, and never captures two frames back-to-back.
pub(crate) fn next_capture_due(last_frame: Duration, regular: Duration, response: Option<Duration>) -> Duration {
    next_capture_due_with(last_frame, regular, response, REPAINT)
}

pub(crate) fn next_capture_due_with(
    last_frame: Duration,
    regular: Duration,
    response: Option<Duration>,
    repaint: Duration,
) -> Duration {
    response
        .unwrap_or(regular)
        .min(regular.saturating_add(repaint))
        .max(last_frame.saturating_add(repaint))
}

/// Schedule a post-action repaint deadline after `actions` mutating commands.
/// A burst of multiple actions gets two repaint intervals so the final command's
/// effect settles before capture.
pub(crate) fn schedule_repaint(now: Duration, actions: u8, current: Option<Duration>) -> Option<Duration> {
    schedule_repaint_with(now, actions, current, REPAINT)
}

pub(crate) fn schedule_repaint_with(
    now: Duration,
    actions: u8,
    current: Option<Duration>,
    repaint: Duration,
) -> Option<Duration> {
    if actions == 0 {
        return current;
    }
    let delay = if actions > 1 || current.is_some() {
        repaint * 2
    } else {
        repaint
    };
    Some(now.saturating_add(delay))
}

/// Commands sent from the UI thread to an interactive session worker.
#[derive(Debug)]
pub enum WorkerCmd {
    Submit {
        text: String,
        replay: bool,
    },
    ConfirmReply {
        id: String,
        approved: bool,
    },
    AnswerInsert {
        text: String,
    },
    AudioChunk(Vec<u8>),
    AudioEnd,
    LiveStart {
        provider: Option<String>,
        speak: Option<bool>,
    },
    LiveStop,
    MemorySet(String),
    DrawEvent(DrawEvent),
    Stop,
    Shutdown,
}

/// The user monitor plus the app's own Stop button: a pressed Stop reads as
/// Esc twice, so it takes the same path (NACK, release, stop).
pub fn with_stop(mut monitor: UserMonitor, stop: Arc<AtomicBool>) -> UserMonitor {
    let clock = Instant::now();
    Box::new(move || {
        let mut events = monitor();
        if stop.swap(false, Ordering::SeqCst) {
            events.extend(hooks::hooks_lost(clock.elapsed().as_secs_f64()));
        }
        events
    })
}

/// Run one task and report it. Always ends with [`SessionEvent::Ended`].
pub fn run<T: Transport>(
    cfg: ClientConfig,
    connect: impl FnOnce() -> Result<T, String>,
    backends: Backends,
    monitor: UserMonitor,
    text: &str,
    budget: Duration,
    emit: &mut dyn FnMut(SessionEvent),
) {
    let (_tx, rx) = std::sync::mpsc::channel();
    run_interactive(
        cfg, connect, backends, monitor, text, false, None, rx, None, budget, emit,
    );
}

/// Run one interactive task (supporting confirm replies, draw events, audio,
/// memory, answer insert, etc.). Always ends with [`SessionEvent::Ended`].
#[allow(clippy::too_many_arguments)]
pub fn run_interactive<T: Transport>(
    cfg: ClientConfig,
    connect: impl FnOnce() -> Result<T, String>,
    backends: Backends,
    monitor: UserMonitor,
    text: &str,
    replay: bool,
    initial_memory: Option<&str>,
    cmds: Receiver<WorkerCmd>,
    voice_out: Option<VoiceOutHandler>,
    budget: Duration,
    emit: &mut dyn FnMut(SessionEvent),
) {
    emit(SessionEvent::Submitted { text: text.to_string() });
    let mut stopped = false;
    let outcome = (|| {
        let t = match connect() {
            Ok(t) => t,
            Err(e) => {
                emit(SessionEvent::Unreachable {
                    note: unreachable_note(&e),
                });
                return Err(e);
            }
        };
        let mut c = Client::new(cfg, t, backends);
        c.set_user_monitor(monitor);
        if let Some(vo) = voice_out {
            c.set_voice_out(vo);
        }
        let draw_queue = Arc::new(std::sync::Mutex::new(Vec::<DrawAction>::new()));
        let dq = draw_queue.clone();
        c.set_draw_handler(Box::new(move |action| {
            if let Ok(mut q) = dq.lock() {
                q.push(action);
            }
            Ok(())
        }));
        let pointer_queue = Arc::new(std::sync::Mutex::new(Vec::<PointerHint>::new()));
        let pq = pointer_queue.clone();
        c.set_pointer_handler(Box::new(move |hint| {
            if let Ok(mut q) = pq.lock() {
                q.push(hint);
            }
        }));
        let created = c.start(Duration::from_secs(5))?;
        emit(SessionEvent::Connected {
            brain: created.brain,
            voice_local: created.voice_local.unwrap_or(false),
        });
        if let Some(mem) = initial_memory
            && !mem.trim().is_empty()
        {
            let _ = c.send_memory(mem);
        }
        c.capture_once()?;
        c.send_text_ex(text, replay)?;
        let r = follow(&mut c, &cmds, &draw_queue, &pointer_queue, budget, emit);
        stopped = c.stopped();
        let _ = c.release_input();
        r
    })();
    emit(SessionEvent::Ended {
        error: if stopped { None } else { outcome.err() },
        stopped,
    });
}

/// Optional immediate notifier for pointer actions so the UI companion starts
/// flying before a Drive-mode smooth glide finishes.
pub type PointerPush = Arc<dyn Fn(SessionEvent) + Send + Sync>;

/// Run a persistent interactive session (for Live mode, hold-to-talk voice,
/// answer insert, and sequential tasks) until `WorkerCmd::Shutdown` or disconnect.
#[allow(clippy::too_many_arguments)]
pub fn run_persistent<T: Transport>(
    cfg: ClientConfig,
    connect: impl FnOnce() -> Result<T, String>,
    backends: Backends,
    monitor: UserMonitor,
    initial_memory: Option<&str>,
    cmds: Receiver<WorkerCmd>,
    voice_out: Option<VoiceOutHandler>,
    state_probe: Option<StateProbe>,
    draw_paused: Arc<AtomicBool>,
    pointer_push: Option<PointerPush>,
    emit: &mut dyn FnMut(SessionEvent),
) {
    run_persistent_with_speed(
        cfg,
        connect,
        backends,
        monitor,
        initial_memory,
        cmds,
        voice_out,
        state_probe,
        draw_paused,
        pointer_push,
        None,
        emit,
    );
}

/// Same as [`run_persistent`], honoring a live-updated post-action repaint delay (in ms)
/// controlled by Settings > General > Speed.
#[allow(clippy::too_many_arguments)]
pub fn run_persistent_with_speed<T: Transport>(
    cfg: ClientConfig,
    connect: impl FnOnce() -> Result<T, String>,
    backends: Backends,
    monitor: UserMonitor,
    initial_memory: Option<&str>,
    cmds: Receiver<WorkerCmd>,
    voice_out: Option<VoiceOutHandler>,
    mut state_probe: Option<StateProbe>,
    draw_paused: Arc<AtomicBool>,
    pointer_push: Option<PointerPush>,
    repaint_ms: Option<Arc<AtomicU64>>,
    emit: &mut dyn FnMut(SessionEvent),
) {
    let t = match connect() {
        Ok(t) => t,
        Err(e) => {
            emit(SessionEvent::Unreachable {
                note: unreachable_note(&e),
            });
            return;
        }
    };
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(monitor);
    if let Some(vo) = voice_out {
        c.set_voice_out(vo);
    }
    let draw_queue = Arc::new(std::sync::Mutex::new(Vec::<DrawAction>::new()));
    let dq = draw_queue.clone();
    let dp = draw_paused;
    c.set_draw_handler(Box::new(move |action| {
        if dp.load(Ordering::Relaxed) && !matches!(action, DrawAction::Clear) {
            return Err("draw_paused".into());
        }
        if let Ok(mut q) = dq.lock() {
            q.push(action);
        }
        Ok(())
    }));
    let pointer_queue = Arc::new(std::sync::Mutex::new(Vec::<PointerHint>::new()));
    let pq = pointer_queue.clone();
    c.set_pointer_handler(Box::new(move |hint| {
        if let Some(push) = &pointer_push {
            push(SessionEvent::PointerAction {
                cmd_id: hint.cmd_id,
                x: hint.x,
                y: hint.y,
                click: hint.click,
            });
        } else if let Ok(mut q) = pq.lock() {
            q.push(hint);
        }
    }));
    let created = match c.start(Duration::from_secs(5)) {
        Ok(cr) => cr,
        Err(e) => {
            emit(SessionEvent::Unreachable {
                note: unreachable_note(&e),
            });
            return;
        }
    };
    emit(SessionEvent::Connected {
        brain: created.brain,
        voice_local: created.voice_local.unwrap_or(false),
    });
    if let Some(mem) = initial_memory
        && !mem.trim().is_empty()
    {
        let _ = c.send_memory(mem);
    }
    let mut push_state = |c: &mut Client<T>| {
        if let Some(probe) = state_probe.as_mut() {
            let (pt, front) = probe();
            let _ = c.send_current_state(pt, front);
        }
    };
    push_state(&mut c);

    let mut reported = c.results.len();
    let mut said = c.said.len();
    let mut running_task = false;
    let mut pending_audio = false;
    let mut inserting: Option<bool> = None;
    let mut live_on = false;
    let mut listening_voice = false;
    let origin = Instant::now();
    let mut last_frame = Duration::ZERO;
    let mut regular = FRAME_PERIOD;
    let mut response: Option<Duration> = None;

    loop {
        let mut drained = 0usize;
        while drained < 64 {
            let cmd = match cmds.try_recv() {
                Ok(cmd) => cmd,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    c.deny_pending_confirm();
                    let _ = c.release_input();
                    if live_on {
                        let _ = c.send_live_stop();
                    }
                    return;
                }
            };
            drained += 1;
            match cmd {
                WorkerCmd::Submit { text, replay } => {
                    emit(SessionEvent::Submitted { text: text.clone() });
                    running_task = true;
                    push_state(&mut c);
                    let _ = c.capture_once();
                    last_frame = origin.elapsed();
                    regular = last_frame.saturating_add(FRAME_PERIOD);
                    response = None;
                    let _ = c.take_actions();
                    if let Err(e) = c.send_text_ex(&text, replay) {
                        running_task = false;
                        emit(SessionEvent::Ended {
                            error: Some(e),
                            stopped: false,
                        });
                    }
                }
                WorkerCmd::ConfirmReply { id, approved } => {
                    let _ = c.reply_confirm(&id, approved);
                }
                WorkerCmd::AnswerInsert { text } => {
                    inserting = Some(false);
                    push_state(&mut c);
                    let _ = c.capture_once();
                    last_frame = origin.elapsed();
                    regular = last_frame.saturating_add(FRAME_PERIOD);
                    response = None;
                    let _ = c.take_actions();
                    if let Err(e) = c.send_answer_insert(&text) {
                        inserting = None;
                        emit(SessionEvent::Ended {
                            error: Some(e),
                            stopped: false,
                        });
                    }
                }
                WorkerCmd::AudioChunk(pcm) => {
                    if !listening_voice && !live_on {
                        listening_voice = true;
                        push_state(&mut c);
                        let _ = c.capture_once();
                        last_frame = origin.elapsed();
                        regular = last_frame.saturating_add(FRAME_PERIOD);
                        response = None;
                    }
                    let _ = c.send_audio(&pcm);
                }
                WorkerCmd::AudioEnd => {
                    listening_voice = false;
                    pending_audio = true;
                    push_state(&mut c);
                    let _ = c.capture_once();
                    last_frame = origin.elapsed();
                    regular = last_frame.saturating_add(FRAME_PERIOD);
                    response = None;
                    let _ = c.take_actions();
                    if let Err(e) = c.send_audio_end() {
                        pending_audio = false;
                        if !running_task {
                            emit(SessionEvent::Ended {
                                error: Some(e),
                                stopped: false,
                            });
                        }
                    }
                }
                WorkerCmd::LiveStart { provider, speak } => {
                    live_on = true;
                    push_state(&mut c);
                    let _ = c.capture_once();
                    last_frame = origin.elapsed();
                    regular = last_frame.saturating_add(FRAME_PERIOD);
                    response = None;
                    let _ = c.take_actions();
                    let _ = c.send_live_start(provider, speak);
                }
                WorkerCmd::LiveStop => {
                    live_on = false;
                    if !running_task && inserting.is_none() {
                        response = None;
                        let _ = c.take_actions();
                    }
                    let _ = c.send_live_stop();
                }
                WorkerCmd::MemorySet(mem) => {
                    let _ = c.send_memory(&mem);
                }
                WorkerCmd::DrawEvent(ev) => {
                    let _ = c.send_draw_event(&ev);
                }
                WorkerCmd::Stop => {
                    c.deny_pending_confirm();
                    let _ = c.release_input();
                    if live_on {
                        let _ = c.send_live_stop();
                        emit(SessionEvent::LiveState {
                            on: false,
                            provider: None,
                            error: None,
                        });
                    }
                    if running_task || pending_audio || inserting.is_some() || listening_voice {
                        emit(SessionEvent::Ended {
                            error: None,
                            stopped: true,
                        });
                    }
                    return;
                }
                WorkerCmd::Shutdown => {
                    c.deny_pending_confirm();
                    let _ = c.release_input();
                    if live_on {
                        let _ = c.send_live_stop();
                    }
                    return;
                }
            }
        }

        if let Err(e) = c.poll_user() {
            c.deny_pending_confirm();
            if live_on {
                emit(SessionEvent::LiveState {
                    on: false,
                    provider: None,
                    error: None,
                });
            }
            if running_task || pending_audio || inserting.is_some() || listening_voice {
                emit(SessionEvent::Ended {
                    error: Some(e),
                    stopped: false,
                });
            } else {
                emit(SessionEvent::Unreachable { note: e });
            }
            return;
        }
        if c.stopped() {
            c.deny_pending_confirm();
            if live_on {
                let _ = c.send_live_stop();
                emit(SessionEvent::LiveState {
                    on: false,
                    provider: None,
                    error: None,
                });
            }
            emit(SessionEvent::Ended {
                error: None,
                stopped: true,
            });
            return;
        }
        let now = origin.elapsed();
        let repaint = repaint_ms
            .as_ref()
            .map(|a| Duration::from_millis(a.load(Ordering::Relaxed).clamp(80, 1000)))
            .unwrap_or(REPAINT);
        let streaming_frames = running_task || live_on || inserting.is_some();
        let pump_wait = if streaming_frames {
            next_capture_due_with(last_frame, regular, response, repaint)
                .saturating_sub(now)
                .min(Duration::from_millis(50))
        } else {
            Duration::from_millis(50)
        };
        let event = match c.pump(pump_wait) {
            Ok(ev) => ev,
            Err(e) => {
                c.deny_pending_confirm();
                if live_on {
                    emit(SessionEvent::LiveState {
                        on: false,
                        provider: None,
                        error: None,
                    });
                }
                if running_task || pending_audio || inserting.is_some() {
                    emit(SessionEvent::Ended {
                        error: Some(e.clone()),
                        stopped: false,
                    });
                }
                emit(SessionEvent::Unreachable {
                    note: unreachable_note(&e),
                });
                return;
            }
        };
        if let Some(ev) = &event {
            let mut insert_finished = false;
            match ev {
                BrainEvent::LiveState(ls) => {
                    live_on = ls.on;
                }
                BrainEvent::TaskUpdated(t) if matches!(t.state.as_str(), "active" | "running" | "in_progress") => {
                    running_task = true;
                    pending_audio = false;
                }
                BrainEvent::Commands(_) if inserting == Some(false) => {
                    inserting = Some(true);
                }
                BrainEvent::Label(l) if l.label == "Paused" => {
                    pending_audio = false;
                    inserting = None;
                }
                BrainEvent::Label(l)
                    if l.label == "Listening" && matches!(l.detail.as_deref(), Some("wake_standby" | "wake_armed")) =>
                {
                    pending_audio = false;
                }
                BrainEvent::Label(l) if l.label == "Listening" && inserting == Some(true) => {
                    inserting = None;
                    insert_finished = true;
                }
                BrainEvent::Error(err) => {
                    if matches!(err.code.as_str(), "audio" | "audio_empty" | "audio_busy") {
                        let had_audio = pending_audio;
                        pending_audio = false;
                        let _ = emit_brain_event(&c, ev, emit);
                        if !running_task && had_audio {
                            response = None;
                            let _ = c.take_actions();
                            emit(SessionEvent::Ended {
                                error: Some(err.message.clone()),
                                stopped: false,
                            });
                        }
                        flush_draws(&draw_queue, emit);
                        flush_pointers(&pointer_queue, emit);
                        flush_results(&c, &mut reported, &mut said, emit);
                        continue;
                    }
                    if err.code == "insert" && inserting.is_some() {
                        inserting = None;
                        let _ = emit_brain_event(&c, ev, emit);
                        flush_draws(&draw_queue, emit);
                        flush_pointers(&pointer_queue, emit);
                        flush_results(&c, &mut reported, &mut said, emit);
                        continue;
                    }
                    if running_task || pending_audio || inserting.is_some() {
                        // Brain failed before/during a task (e.g. missing key): ensure UI does not stay stuck.
                        running_task = false;
                        pending_audio = false;
                        inserting = None;
                        response = None;
                        let _ = c.take_actions();
                        let _ = emit_brain_event(&c, ev, emit);
                        emit(SessionEvent::Ended {
                            error: Some(err.message.clone()),
                            stopped: false,
                        });
                        flush_draws(&draw_queue, emit);
                        flush_pointers(&pointer_queue, emit);
                        flush_results(&c, &mut reported, &mut said, emit);
                        continue;
                    }
                }
                _ => {}
            }
            let ended = emit_brain_event(&c, ev, emit);
            if let Some(res) = ended {
                if running_task || pending_audio {
                    running_task = false;
                    pending_audio = false;
                    response = None;
                    let _ = c.take_actions();
                    emit(SessionEvent::Ended {
                        error: res.err(),
                        stopped: false,
                    });
                }
            } else if insert_finished && !running_task {
                response = None;
                let _ = c.take_actions();
                emit(SessionEvent::Ended {
                    error: None,
                    stopped: false,
                });
            }
        }
        flush_draws(&draw_queue, emit);
        flush_pointers(&pointer_queue, emit);
        flush_results(&c, &mut reported, &mut said, emit);
        if c.stopped() {
            c.deny_pending_confirm();
            if live_on {
                let _ = c.send_live_stop();
                emit(SessionEvent::LiveState {
                    on: false,
                    provider: None,
                    error: None,
                });
            }
            emit(SessionEvent::Ended {
                error: None,
                stopped: true,
            });
            return;
        }
        let actions = c.take_actions();
        let now = origin.elapsed();
        if actions != 0 {
            response = schedule_repaint_with(now, actions, response, repaint);
        }
        let streaming_frames = running_task || live_on || inserting.is_some();
        if streaming_frames && now >= next_capture_due_with(last_frame, regular, response, repaint) {
            if let Err(e) = c.poll_user() {
                c.deny_pending_confirm();
                if live_on {
                    emit(SessionEvent::LiveState {
                        on: false,
                        provider: None,
                        error: None,
                    });
                }
                if running_task || pending_audio || inserting.is_some() || listening_voice {
                    emit(SessionEvent::Ended {
                        error: Some(e),
                        stopped: false,
                    });
                } else {
                    emit(SessionEvent::Unreachable { note: e });
                }
                return;
            }
            if c.stopped() {
                c.deny_pending_confirm();
                if live_on {
                    let _ = c.send_live_stop();
                    emit(SessionEvent::LiveState {
                        on: false,
                        provider: None,
                        error: None,
                    });
                }
                emit(SessionEvent::Ended {
                    error: None,
                    stopped: true,
                });
                return;
            }
            push_state(&mut c);
            let _ = c.capture_once();
            response = response.filter(|at| *at > now);
            last_frame = origin.elapsed();
            if now >= regular {
                regular = last_frame.saturating_add(FRAME_PERIOD);
            }
        }
    }
}

/// Can the brain be reached? One `session.create`, then close.
pub fn check<T: Transport>(
    cfg: ClientConfig,
    connect: impl FnOnce() -> Result<T, String>,
    backends: Backends,
) -> SessionEvent {
    match connect().and_then(|t| Client::new(cfg, t, backends).start(Duration::from_secs(5))) {
        Ok(created) => SessionEvent::Connected {
            brain: created.brain,
            voice_local: created.voice_local.unwrap_or(false),
        },
        Err(e) => SessionEvent::Unreachable {
            note: unreachable_note(&e),
        },
    }
}

pub fn unreachable_note(e: &str) -> String {
    if e.starts_with("cannot reach the brain") {
        "The Freefall brain isn't running on this PC. Start it (Freefall Brain in the Start menu), then retry.".into()
    } else {
        format!("The brain didn't answer: {e}")
    }
}

fn flush_draws(draw_queue: &Arc<std::sync::Mutex<Vec<DrawAction>>>, emit: &mut dyn FnMut(SessionEvent)) {
    if let Ok(mut q) = draw_queue.lock() {
        for action in q.drain(..) {
            emit(SessionEvent::Draw(action));
        }
    }
}

fn flush_pointers(pointer_queue: &Arc<std::sync::Mutex<Vec<PointerHint>>>, emit: &mut dyn FnMut(SessionEvent)) {
    if let Ok(mut q) = pointer_queue.lock() {
        for hint in q.drain(..) {
            emit(SessionEvent::PointerAction {
                cmd_id: hint.cmd_id,
                x: hint.x,
                y: hint.y,
                click: hint.click,
            });
        }
    }
}

fn flush_results<T: Transport>(
    c: &Client<T>,
    reported: &mut usize,
    said: &mut usize,
    emit: &mut dyn FnMut(SessionEvent),
) {
    for r in &c.results[*reported..] {
        emit(SessionEvent::Result {
            cmd_id: r.cmd_id.clone(),
            ok: r.ok,
            error: r.error.clone(),
        });
    }
    *reported = c.results.len();
    for s in &c.said[*said..] {
        emit(SessionEvent::Said { text: s.clone() });
    }
    *said = c.said.len();
}

/// Translate one decoded [`BrainEvent`] into [`SessionEvent`]s.
/// Returns `Some(Ok(()))` on task done, `Some(Err(...))` on task stopped.
fn emit_brain_event<T: Transport>(
    c: &Client<T>,
    event: &BrainEvent,
    emit: &mut dyn FnMut(SessionEvent),
) -> Option<Result<(), String>> {
    match event {
        BrainEvent::Label(l) => emit(SessionEvent::Label {
            label: l.label.clone(),
            detail: l.detail.clone(),
        }),
        BrainEvent::Commands(cmds) => {
            for cmd in &cmds.cmds {
                emit(SessionEvent::Planned {
                    cmd_id: cmd.cmd_id.clone(),
                    line: cmd.line.clone(),
                });
            }
        }
        BrainEvent::ConfirmRequest(r) => {
            if c.cfg.confirm == ConfirmPolicy::Ask && !c.stopped() {
                emit(SessionEvent::ConfirmRequested {
                    id: r.confirm_id.clone(),
                    summary: r.summary.clone(),
                    countdown_s: r.countdown_s,
                });
            } else {
                emit(SessionEvent::Confirm {
                    summary: r.summary.clone(),
                    approved: c.cfg.confirm == ConfirmPolicy::Approve && !c.stopped(),
                });
            }
        }
        BrainEvent::SafetyStarted(s) => {
            let target = s.target.as_ref().and_then(|t| {
                c.mapping_for(s.frame_seq)
                    .and_then(|m| m.to_global(t.x.round() as i64, t.y.round() as i64).ok())
            });
            emit(SessionEvent::SafetyStarted {
                cmd_id: s.cmd_id.clone(),
                target,
            });
        }
        BrainEvent::SafetyFinished(s) => {
            emit(SessionEvent::SafetyFinished {
                cmd_id: s.cmd_id.clone(),
                outcome: s.outcome.map(|o| format!("{o:?}").to_lowercase()),
                withdrawn: s.withdrawn.unwrap_or(false),
            });
        }
        BrainEvent::ClockReport(cr) => {
            emit(SessionEvent::Clock {
                cmd_id: cr.cmd_id.clone(),
                clocks: StepClocks {
                    obs: cr.obs,
                    net: cr.net,
                    inf: cr.inf,
                    line: cr.line,
                    disp: cr.disp,
                    app: cr.app,
                    fb: cr.fb,
                },
            });
        }
        BrainEvent::Error(e) => {
            emit(SessionEvent::BrainError {
                code: e.code.clone(),
                message: e.message.clone(),
            });
        }
        BrainEvent::LiveState(ls) => {
            emit(SessionEvent::LiveState {
                on: ls.on,
                provider: ls.provider.clone(),
                error: ls.error.clone(),
            });
        }
        BrainEvent::LiveTranscript(lt) => {
            emit(SessionEvent::LiveTranscript {
                user: matches!(lt.role, freefall_client_core::protocol::Speaker::User),
                text: lt.text.clone(),
                is_final: lt.is_final.unwrap_or(false),
            });
        }
        BrainEvent::LiveActivity(la) => {
            emit(SessionEvent::LiveActivity {
                user: matches!(la.who, freefall_client_core::protocol::Speaker::User),
                active: la.active,
                interrupted: la.interrupted.unwrap_or(false),
            });
        }
        BrainEvent::InkDraw(ink) => {
            emit(SessionEvent::InkDraw(ink.clone()));
        }
        BrainEvent::TaskUpdated(t) => {
            emit(SessionEvent::TaskUpdated {
                title: t.title.clone(),
                state: t.state.clone(),
                origin: t.origin.clone(),
            });
            match t.state.as_str() {
                "done" => return Some(Ok(())),
                "stopped" => return Some(Err("task stopped".to_string())),
                _ => {}
            }
        }
        _ => {}
    }
    None
}

/// Answer the brain until the task ends, reporting as it goes. Same loop as
/// the command line's: poll the user, pump, handle interactive commands,
/// refresh the frame each second.
fn follow<T: Transport>(
    c: &mut Client<T>,
    cmds: &Receiver<WorkerCmd>,
    draw_queue: &Arc<std::sync::Mutex<Vec<DrawAction>>>,
    pointer_queue: &Arc<std::sync::Mutex<Vec<PointerHint>>>,
    budget: Duration,
    emit: &mut dyn FnMut(SessionEvent),
) -> Result<(), String> {
    let start = Instant::now();
    let mut last_frame = Duration::ZERO;
    let mut regular = FRAME_PERIOD;
    let mut response: Option<Duration> = None;
    let mut reported = c.results.len();
    let mut said = c.said.len();
    let _ = c.take_actions();
    loop {
        while let Ok(cmd) = cmds.try_recv() {
            match cmd {
                WorkerCmd::ConfirmReply { id, approved } => {
                    c.reply_confirm(&id, approved)?;
                }
                WorkerCmd::DrawEvent(ev) => {
                    let _ = c.send_draw_event(&ev);
                }
                WorkerCmd::MemorySet(mem) => {
                    let _ = c.send_memory(&mem);
                }
                WorkerCmd::Stop | WorkerCmd::Shutdown => {
                    return Ok(());
                }
                _ => {}
            }
        }
        let now = start.elapsed();
        let remaining = budget.saturating_sub(now);
        if remaining.is_zero() {
            return Err("timed out before the task ended".into());
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        let wait = remaining
            .min(next_capture_due(last_frame, regular, response).saturating_sub(now))
            .min(Duration::from_millis(60));
        let event = c.pump(wait)?;
        let ended = event.as_ref().and_then(|ev| emit_brain_event(c, ev, emit));
        flush_draws(draw_queue, emit);
        flush_pointers(pointer_queue, emit);
        flush_results(c, &mut reported, &mut said, emit);
        if c.stopped() {
            return Ok(());
        }
        if let Some(r) = ended {
            return r;
        }
        let now = start.elapsed();
        let actions = c.take_actions();
        if actions != 0 {
            response = schedule_repaint(now, actions, response);
        }
        if now >= next_capture_due(last_frame, regular, response) {
            c.poll_user()?;
            if c.stopped() {
                return Ok(());
            }
            c.capture_once()?;
            response = response.filter(|at| *at > now);
            last_frame = start.elapsed();
            if now >= regular {
                regular = last_frame.saturating_add(FRAME_PERIOD);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::fakes;
    use freefall_client_core::protocol::{encode, ev};
    use freefall_client_core::transport::mem_pair;
    use serde_json::json;

    fn brain_script(brain: &mut impl Transport, events: &[(&str, serde_json::Value)]) {
        for (i, (kind, data)) in events.iter().enumerate() {
            brain
                .send_text(encode(kind, Some("s_1"), 0.0, i as u64 + 1, data))
                .unwrap();
        }
    }

    #[test]
    fn a_task_reports_its_steps_in_order() {
        let (transport, mut brain) = mem_pair();
        brain_script(
            &mut brain,
            &[
                (ev::SESSION_CREATED, json!({"session": "s_1", "brain": "test"})),
                (ev::LABEL_UPDATED, json!({"label": "Working"})),
                (
                    ev::COMMANDS,
                    json!({"cmds": [{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1}]}),
                ),
                (ev::SAY, json!({"text": "Clicked it"})),
                (
                    ev::TASK_UPDATED,
                    json!({"task_id": 1, "state": "done", "title": "Click"}),
                ),
            ],
        );
        let (backends, _) = fakes::backends(None);
        let mut events = Vec::new();
        let stop = Arc::new(AtomicBool::new(false));
        run(
            ClientConfig::new("freefall-windows/0.1"),
            || Ok(transport),
            backends,
            with_stop(Box::new(Vec::new), stop),
            "click it",
            Duration::from_secs(5),
            &mut |e| events.push(e),
        );
        let kinds: Vec<String> = events
            .iter()
            .map(|e| format!("{e:?}").split([' ', '{', '(']).next().unwrap().to_string())
            .collect();
        assert_eq!(
            kinds,
            [
                "Submitted",
                "Connected",
                "Label",
                "Planned",
                "PointerAction",
                "Result",
                "Said",
                "TaskUpdated",
                "Ended"
            ]
        );
        assert!(
            matches!(&events[4], SessionEvent::PointerAction { click: true, .. }),
            "{:?}",
            events[4]
        );
        assert!(
            matches!(&events[5], SessionEvent::Result { ok: true, .. }),
            "{:?}",
            events[5]
        );
        assert!(matches!(
            events.last(),
            Some(SessionEvent::Ended {
                error: None,
                stopped: false
            })
        ));
    }

    #[test]
    fn stop_ends_the_task_as_esc_twice_does() {
        let (transport, mut brain) = mem_pair();
        brain_script(
            &mut brain,
            &[(ev::SESSION_CREATED, json!({"session": "s_1", "brain": "test"}))],
        );
        let (backends, _) = fakes::backends(None);
        let stop = Arc::new(AtomicBool::new(true));
        let mut events = Vec::new();
        run(
            ClientConfig::new("freefall-windows/0.1"),
            || Ok(transport),
            backends,
            with_stop(Box::new(Vec::new), stop),
            "anything",
            Duration::from_secs(5),
            &mut |e| events.push(e),
        );
        assert!(matches!(
            events.last(),
            Some(SessionEvent::Ended {
                error: None,
                stopped: true
            })
        ));
    }

    #[test]
    fn no_brain_is_said_plainly() {
        let (backends, _) = fakes::backends(None);
        let e = check::<freefall_client_core::transport::MemTransport>(
            ClientConfig::new("freefall-windows/0.1"),
            || Err("cannot reach the brain: refused".into()),
            backends,
        );
        assert!(matches!(e, SessionEvent::Unreachable { note } if note.contains("isn't running")));
    }

    #[test]
    fn persistent_voice_task_emits_ended_and_stop_denies_pending_confirm() {
        let (transport, mut brain) = mem_pair();
        brain_script(
            &mut brain,
            &[
                (ev::SESSION_CREATED, json!({"session": "s_1", "brain": "test"})),
                (
                    ev::TASK_UPDATED,
                    json!({"task_id": 1, "state": "running", "title": "Voice"}),
                ),
                (
                    ev::TASK_UPDATED,
                    json!({"task_id": 1, "state": "done", "title": "Voice"}),
                ),
                (
                    ev::CONFIRM_REQUEST,
                    json!({"confirm_id": "cf_1", "summary": "Send email", "countdown_s": 5.0}),
                ),
            ],
        );
        let (backends, _) = fakes::backends(None);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(WorkerCmd::AudioChunk(vec![0u8; 320])).unwrap();
        tx.send(WorkerCmd::AudioEnd).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let mut cfg = ClientConfig::new("freefall-windows/0.1");
        cfg.confirm = ConfirmPolicy::Ask;
        let mut events = Vec::new();
        let tx_stop = tx.clone();
        run_persistent(
            cfg,
            || Ok(transport),
            backends,
            with_stop(Box::new(Vec::new), stop),
            None,
            rx,
            None,
            None,
            paused,
            None,
            &mut |e| {
                if matches!(e, SessionEvent::ConfirmRequested { .. }) {
                    let _ = tx_stop.send(WorkerCmd::Stop);
                }
                events.push(e);
            },
        );
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::Ended {
                error: None,
                stopped: false
            }
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, SessionEvent::ConfirmRequested { id, .. } if id == "cf_1"))
        );
        // Brain must receive fail-closed confirm.reply(approved=false) on Stop.
        let mut saw_deny = false;
        while let Ok(Some(inc)) = brain.recv(Duration::from_millis(5)) {
            match inc {
                freefall_client_core::transport::Incoming::Closed => break,
                freefall_client_core::transport::Incoming::Text(msg)
                    if msg.contains("\"confirm.reply\"") && msg.contains("\"approved\":false") =>
                {
                    saw_deny = true;
                }
                _ => {}
            }
        }
        assert!(saw_deny, "expected fail-closed confirm.reply on Stop");
    }

    #[test]
    fn persistent_worker_sends_client_state_and_reports_brain_errors_as_failed() {
        use freefall_client_core::privacy::{CaptureScope, TargetBinding};
        let target = TargetBinding {
            pid: 42,
            start_time: 99,
        };
        let (transport, mut brain) = mem_pair();
        brain_script(
            &mut brain,
            &[
                (ev::SESSION_CREATED, json!({"session": "s_2", "brain": "test"})),
                (ev::ERROR, json!({"code": "missing_key", "message": "No OpenAI key"})),
            ],
        );
        let (backends, _) = fakes::backends(Some(target));
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(WorkerCmd::Submit {
            text: "open notepad".into(),
            replay: false,
        })
        .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let mut cfg = ClientConfig::new("freefall-windows/0.1");
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: target,
            name: "Notepad".into(),
        };
        let probe: StateProbe = Box::new(move || (Point { x: 100.0, y: 200.0 }, Some(target)));
        let tx_done = tx.clone();
        let mut events = Vec::new();
        run_persistent(
            cfg,
            || Ok(transport),
            backends,
            with_stop(Box::new(Vec::new), stop),
            None,
            rx,
            None,
            Some(probe),
            paused,
            None,
            &mut |e| {
                if matches!(e, SessionEvent::Ended { .. }) {
                    let _ = tx_done.send(WorkerCmd::Shutdown);
                }
                events.push(e);
            },
        );
        // BrainError mid-task must emit Ended with error: Some(...) rather than green Done.
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::Ended {
                error: Some(msg),
                stopped: false
            } if msg.contains("No OpenAI key")
        )));
        let mut saw_state = false;
        while let Ok(Some(inc)) = brain.recv(Duration::from_millis(5)) {
            match inc {
                freefall_client_core::transport::Incoming::Closed => break,
                freefall_client_core::transport::Incoming::Text(msg)
                    if msg.contains("\"client.state\"") && msg.contains("\"frontmost_app\":\"Notepad\"") =>
                {
                    saw_state = true;
                }
                _ => {}
            }
        }
        assert!(saw_state, "expected client.state with frontmost_app for Private mode");
    }

    #[test]
    fn repaint_scheduler_captures_promptly_after_actions_and_coalesces_bursts() {
        let last = Duration::ZERO;
        let regular = Duration::from_secs(1);
        // Without actions, waits for the regular 1 s refresh.
        assert_eq!(next_capture_due(last, regular, None), Duration::from_secs(1));

        // Single action at t=100ms schedules one repaint (250ms -> 350ms), well before 1 s.
        let r1 = schedule_repaint(Duration::from_millis(100), 1, None);
        assert_eq!(r1, Some(Duration::from_millis(350)));
        assert_eq!(next_capture_due(last, regular, r1), Duration::from_millis(350));

        // A burst of actions or a second action before capture coalesces to 2x repaint (500ms).
        let r2 = schedule_repaint(Duration::from_millis(200), 1, r1);
        assert_eq!(r2, Some(Duration::from_millis(700)));
        let r_burst = schedule_repaint(Duration::from_millis(100), 2, None);
        assert_eq!(r_burst, Some(Duration::from_millis(600)));

        // Action right before regular 1 s refresh defers capture by at most one repaint so it paints first.
        let r_late = schedule_repaint(Duration::from_millis(950), 1, None);
        assert_eq!(next_capture_due(last, regular, r_late), Duration::from_millis(1200));

        // Never captures two frames back-to-back within one REPAINT interval.
        assert_eq!(
            next_capture_due(Duration::from_millis(900), regular, Some(Duration::from_millis(950))),
            Duration::from_millis(1150)
        );
    }

    #[test]
    fn speed_setting_controls_post_action_repaint_delay() {
        assert_eq!(repaint_for_speed(0.0), Duration::from_millis(500));
        assert_eq!(repaint_for_speed(0.25), Duration::from_millis(500));
        assert_eq!(repaint_for_speed(0.5), Duration::from_millis(250));
        assert_eq!(repaint_for_speed(0.75), Duration::from_millis(120));
        assert_eq!(repaint_for_speed(1.0), Duration::from_millis(120));
        assert_eq!(repaint_for_speed(f32::NAN), Duration::from_millis(250));
        assert_eq!(repaint_for_speed(f32::INFINITY), Duration::from_millis(250));

        let last = Duration::ZERO;
        let regular = Duration::from_secs(1);
        let fast = repaint_for_speed(1.0);
        let careful = repaint_for_speed(0.0);
        let r_fast = schedule_repaint_with(Duration::from_millis(100), 1, None, fast);
        let r_careful = schedule_repaint_with(Duration::from_millis(100), 1, None, careful);
        assert_eq!(
            next_capture_due_with(last, regular, r_fast, fast),
            Duration::from_millis(220)
        );
        assert_eq!(
            next_capture_due_with(last, regular, r_careful, careful),
            Duration::from_millis(600)
        );
    }

    #[test]
    fn persistent_worker_captures_promptly_after_drive_action() {
        let (transport, mut brain) = mem_pair();
        brain_script(
            &mut brain,
            &[
                (ev::SESSION_CREATED, json!({"session": "s_3", "brain": "test"})),
                (
                    ev::COMMANDS,
                    json!({"cmds": [{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"}]}),
                ),
            ],
        );
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(WorkerCmd::Submit {
            text: "open edge".into(),
            replay: false,
        })
        .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let mut cfg = ClientConfig::new("freefall-windows/0.1");
        cfg.mode = freefall_client_core::protocol::Mode::Drive;
        cfg.drive_consent = true;

        let handle = std::thread::spawn(move || {
            let (backends, _) = fakes::backends(None);
            let mut events = Vec::new();
            run_persistent(
                cfg,
                || Ok(transport),
                backends,
                with_stop(Box::new(Vec::new), stop),
                None,
                rx,
                None,
                None,
                paused,
                None,
                &mut |e| events.push(e),
            );
            events
        });

        // Count binary screen frames arriving within 600ms (must see initial + post-action repaint < 1s).
        let deadline = Instant::now() + Duration::from_millis(650);
        let mut frames = 0usize;
        while Instant::now() < deadline && frames < 2 {
            if let Ok(Some(freefall_client_core::transport::Incoming::Binary(_))) =
                brain.recv(Duration::from_millis(50))
            {
                frames += 1;
            }
        }
        let _ = tx.send(WorkerCmd::Shutdown);
        let _ = handle.join().unwrap();
        assert!(
            frames >= 2,
            "expected initial frame plus post-action repaint frame within 650ms, got {frames}"
        );
    }

    #[test]
    fn persistent_worker_isolates_audio_errors_completes_insert_and_exits_on_disconnect() {
        // 1. AnswerInsert completes on Label("Listening") after Commands, emitting Ended(Ok),
        //    and dropping `tx` causes `run_persistent` to exit immediately (no Monitor leak).
        let (transport, mut brain) = mem_pair();
        brain_script(
            &mut brain,
            &[
                (ev::SESSION_CREATED, json!({"session": "s_ins", "brain": "test"})),
                (
                    ev::COMMANDS,
                    json!({"cmds": [{"cmd_id": "ins1", "line": "type \"hi\"", "frame_seq": 1, "mode": "dry-run"}]}),
                ),
                (ev::LABEL_UPDATED, json!({"label": "Listening"})),
            ],
        );
        let (backends, _) = fakes::backends(None);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(WorkerCmd::AnswerInsert { text: "hi".into() }).unwrap();
        let mut events = Vec::new();
        let mut tx_opt = Some(tx);
        run_persistent(
            ClientConfig::new("freefall-windows/0.1"),
            || Ok(transport),
            backends,
            with_stop(Box::new(Vec::new), Arc::new(AtomicBool::new(false))),
            None,
            rx,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            &mut |e| {
                if matches!(
                    e,
                    SessionEvent::Ended {
                        error: None,
                        stopped: false
                    }
                ) {
                    // Drop the sender instead of sending Shutdown: worker must exit on Disconnected.
                    let _ = tx_opt.take();
                }
                events.push(e);
            },
        );
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::Ended {
                error: None,
                stopped: false
            }
        )));

        // 2. Voice error (`audio_empty`) arriving while a real planner task is running
        //    emits BrainError without terminating the active task prematurely.
        let (transport2, mut brain2) = mem_pair();
        brain_script(
            &mut brain2,
            &[
                (ev::SESSION_CREATED, json!({"session": "s_aud", "brain": "test"})),
                (
                    ev::TASK_UPDATED,
                    json!({"task_id": 7, "state": "active", "title": "Open notes"}),
                ),
                (ev::ERROR, json!({"code": "audio_empty", "message": "No audio"})),
                (
                    ev::TASK_UPDATED,
                    json!({"task_id": 7, "state": "done", "title": "Open notes"}),
                ),
            ],
        );
        let (backends2, _) = fakes::backends(None);
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(WorkerCmd::Submit {
            text: "Open notes".into(),
            replay: false,
        })
        .unwrap();
        tx2.send(WorkerCmd::AudioEnd).unwrap();
        let tx2_stop = tx2.clone();
        let mut events2 = Vec::new();
        run_persistent(
            ClientConfig::new("freefall-windows/0.1"),
            || Ok(transport2),
            backends2,
            with_stop(Box::new(Vec::new), Arc::new(AtomicBool::new(false))),
            None,
            rx2,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            &mut |e| {
                if matches!(e, SessionEvent::Ended { .. }) {
                    let _ = tx2_stop.send(WorkerCmd::Shutdown);
                }
                events2.push(e);
            },
        );
        let ended_events: Vec<_> = events2
            .iter()
            .filter(|e| matches!(e, SessionEvent::Ended { .. }))
            .collect();
        assert_eq!(ended_events.len(), 1, "stray audio_empty must not end the active task");
        assert!(matches!(
            ended_events[0],
            SessionEvent::Ended {
                error: None,
                stopped: false
            }
        ));
        assert!(
            events2
                .iter()
                .any(|e| matches!(e, SessionEvent::BrainError { code, .. } if code == "audio_empty"))
        );

        // 3. Low-level monitor stop while idle still emits Ended { stopped: true } so UI drops mic.
        let (transport3, mut brain3) = mem_pair();
        brain_script(
            &mut brain3,
            &[(ev::SESSION_CREATED, json!({"session": "s_stp", "brain": "test"}))],
        );
        let (backends3, _) = fakes::backends(None);
        let (_tx3, rx3) = std::sync::mpsc::channel();
        let mut events3 = Vec::new();
        run_persistent(
            ClientConfig::new("freefall-windows/0.1"),
            || Ok(transport3),
            backends3,
            with_stop(Box::new(Vec::new), Arc::new(AtomicBool::new(true))),
            None,
            rx3,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            &mut |e| events3.push(e),
        );
        assert!(matches!(
            events3.last(),
            Some(SessionEvent::Ended {
                error: None,
                stopped: true
            })
        ));

        // 4. Wake-standby label clears pending_audio without terminating session or emitting error.
        let (transport4, mut brain4) = mem_pair();
        brain_script(
            &mut brain4,
            &[
                (ev::SESSION_CREATED, json!({"session": "s_wake", "brain": "test"})),
                (
                    ev::LABEL_UPDATED,
                    json!({"label": "Listening", "detail": "wake_standby"}),
                ),
            ],
        );
        let (backends4, _) = fakes::backends(None);
        let (tx4, rx4) = std::sync::mpsc::channel();
        tx4.send(WorkerCmd::AudioEnd).unwrap();
        let tx4_stop = tx4.clone();
        let mut events4 = Vec::new();
        run_persistent(
            ClientConfig::new("freefall-windows/0.1"),
            || Ok(transport4),
            backends4,
            with_stop(Box::new(Vec::new), Arc::new(AtomicBool::new(false))),
            None,
            rx4,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            &mut |e| {
                if matches!(e, SessionEvent::Label { ref detail, .. } if detail.as_deref() == Some("wake_standby")) {
                    let _ = tx4_stop.send(WorkerCmd::Shutdown);
                }
                events4.push(e);
            },
        );
        assert!(events4.iter().any(|e| {
            matches!(
                e,
                SessionEvent::Label { label, detail } if label == "Listening" && detail.as_deref() == Some("wake_standby")
            )
        }));
        assert!(!events4.iter().any(|e| matches!(e, SessionEvent::Ended { .. })));
    }
}
