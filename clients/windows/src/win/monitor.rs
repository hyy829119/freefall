//! The user-input monitor: WH_KEYBOARD_LL and WH_MOUSE_LL on a thread of its
//! own with a message loop. Every event is passed on (CallNextHookEx); a copy
//! goes to the session through a channel, via [`crate::hooks`]. Esc twice
//! stops everything; other user input while the agent works takes over.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use freefall_client_core::safety::{Decision, InputArbiter, PointerRule, UserEvent};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, KillTimer, MSG, MSLLHOOKSTRUCT,
    PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetTimer, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT,
};

use crate::hooks::{self, Pumped};

// Reserve the process-wide sink until both the monitor and its hook thread
// are gone. A delayed worker must never deliver input to a replacement (#803).
static OWNER: Mutex<Weak<()>> = Mutex::new(Weak::new());
/// The session's channel, and a second judge of the same events by the same
/// rules, for while the session waits for another program (#1782).
type Sink = Option<(Sender<UserEvent>, InputArbiter)>;
static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();
/// Mirrors whether the active monitor lost its hooks unexpectedly, so
/// `user_input_count()` and `signals()` can stop Drive/UIA without locking.
/// Reset on `Monitor::start_with_rule()` and after joining the hook thread in `Drop` (#803).
static ACTIVE_LOST: AtomicBool = AtomicBool::new(false);
static CLOCK: OnceLock<Instant> = OnceLock::new();

fn now() -> f64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Key or button presses and scrolls by the user (not the agent's own
/// tagged input), counted on the hook thread. Drive mode reads it between
/// typed characters to stop a long line at once (`keys::TypingWatch`); the
/// events still go to the session, which decides Esc twice or a takeover.
static USER_INPUT: AtomicU64 = AtomicU64::new(0);

/// The user-input count; `u64::MAX` once the hooks are lost (Esc twice can
/// no longer be seen, so typing stops).
pub fn user_input_count() -> u64 {
    if ACTIVE_LOST.load(Ordering::SeqCst) {
        return u64::MAX;
    }
    USER_INPUT.load(Ordering::SeqCst)
}

static STOPS: AtomicU64 = AtomicU64::new(0);
static TAKEOVERS: AtomicU64 = AtomicU64::new(0);

/// How often the user pressed Esc twice, and how often they took over. Both
/// change once the hooks are lost.
pub fn signals() -> (u64, u64) {
    if ACTIVE_LOST.load(Ordering::SeqCst) {
        return (u64::MAX, u64::MAX);
    }
    (STOPS.load(Ordering::SeqCst), TAKEOVERS.load(Ordering::SeqCst))
}

fn clear_sink() {
    if let Some(sink) = SINK.get()
        && let Ok(mut g) = sink.lock()
    {
        *g = None;
    }
}

fn forward(e: Option<UserEvent>) {
    if let Some(e) = &e
        && hooks::counts_as_user_input(e)
    {
        USER_INPUT.fetch_add(1, Ordering::SeqCst);
    }
    if let (Some(e), Some(sink)) = (e, SINK.get())
        && let Ok(mut guard) = sink.lock()
        && let Some((tx, judge)) = guard.as_mut()
    {
        let _ = tx.send(e);
        // After the send: who sees the count change finds the event.
        match judge.observe(e, true) {
            Decision::KillAll => STOPS.fetch_add(1, Ordering::SeqCst),
            Decision::Interrupt => TAKEOVERS.fetch_add(1, Ordering::SeqCst),
            Decision::Ignore => 0,
        };
    }
}

unsafe extern "system" fn keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        forward(hooks::keyboard(wparam.0 as u32, k.vkCode, k.dwExtraInfo, now()));
    }
    // SAFETY: always pass the event on; the monitor never swallows input.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT.
        let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        forward(hooks::mouse_at(wparam.0 as u32, m.pt.x, m.pt.y, m.dwExtraInfo, now()));
    }
    // SAFETY: as above.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct Monitor {
    _owner: Arc<()>,
    post_quit: fn(u32) -> bool,
    rx: Receiver<UserEvent>,
    thread: u32,
    stopping: Arc<AtomicBool>,
    /// Set when the hook loop exits without `Drop` requesting shutdown (hooks are gone).
    lost: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Install both hooks. One monitor per process.
    pub fn start() -> Result<Monitor, String> {
        Self::start_with_rule(PointerRule::Standard)
    }

    /// Install both hooks with the given pointer takeover tolerance rule.
    pub fn start_with_rule(rule: PointerRule) -> Result<Monitor, String> {
        let owner = Arc::new(());
        // Wait briefly if a retiring session worker's Monitor is still tearing down
        // its hook thread (e.g. mic/AEC switch, History Replay, or rapid Stop -> Start).
        let mut acquired = false;
        for attempt in 0..=25 {
            {
                let mut current = OWNER.lock().map_err(|_| "monitor: poisoned")?;
                if current.upgrade().is_none() {
                    *current = Arc::downgrade(&owner);
                    acquired = true;
                    break;
                }
            }
            if attempt < 25 {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        if !acquired {
            return Err("monitor: already running or still shutting down".into());
        }
        let worker_owner = owner.clone();
        let (tx, rx) = channel();
        let sink = SINK.get_or_init(|| Mutex::new(None));
        *sink.lock().map_err(|_| "monitor: poisoned")? = Some((tx, InputArbiter::with_rule(rule)));
        ACTIVE_LOST.store(false, Ordering::SeqCst);
        now();
        let stopping = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(AtomicBool::new(false));
        let thread_stopping = stopping.clone();
        let thread_lost = lost.clone();
        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        let handle = match std::thread::Builder::new()
            .name("freefall-input-monitor".into())
            .spawn(move || {
                let _owner = worker_owner;
                // SAFETY: hooks are installed and removed on this thread, which
                // runs the message loop they need.
                unsafe {
                    let mut msg = MSG::default();
                    // Create this thread's message queue before another thread can post WM_QUIT.
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                    let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module, 0);
                    let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module, 0);
                    let (kb, ms) = match (kb, ms) {
                        (Ok(kb), Ok(ms)) => (kb, ms),
                        (kb, ms) => {
                            if let Ok(h) = kb {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            if let Ok(h) = ms {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            let _ = ready_tx.send(Err("monitor: cannot install the low-level hooks".into()));
                            return;
                        }
                    };
                    // Wake an idle GetMessageW even if posting WM_QUIT fails (#803).
                    let timer = SetTimer(None, 0, 100, None);
                    if timer == 0 {
                        let _ = UnhookWindowsHookEx(kb);
                        let _ = UnhookWindowsHookEx(ms);
                        let _ = ready_tx.send(Err("monitor: cannot create shutdown timer".into()));
                        return;
                    }
                    let started = ready_tx.send(Ok(GetCurrentThreadId())).is_ok();
                    while started && !thread_stopping.load(Ordering::SeqCst) {
                        let step = hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0);
                        match step {
                            Pumped::Message => {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            Pumped::Quit | Pumped::Failed => {
                                // Never spin on -1, and fail safe if the loop ends
                                // without Monitor::drop requesting shutdown (#803).
                                if hooks::loop_lost(step, thread_stopping.load(Ordering::SeqCst)) {
                                    ACTIVE_LOST.store(true, Ordering::SeqCst);
                                    thread_lost.store(true, Ordering::SeqCst);
                                }
                                break;
                            }
                        }
                    }
                    let _ = KillTimer(None, timer);
                    let _ = UnhookWindowsHookEx(kb);
                    let _ = UnhookWindowsHookEx(ms);
                }
            }) {
            Ok(handle) => handle,
            Err(e) => {
                clear_sink();
                return Err(format!("monitor: {e}"));
            }
        };
        let thread = match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(id)) => id,
            Ok(Err(e)) => {
                clear_sink();
                let _ = handle.join();
                return Err(e);
            }
            Err(_) => {
                stopping.store(true, Ordering::SeqCst);
                clear_sink();
                return Err("monitor: hook thread did not start".into());
            }
        };
        Ok(Monitor {
            _owner: owner,
            // SAFETY: wake the monitor's own message queue for prompt shutdown.
            post_quit: |thread| unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok() },
            rx,
            thread,
            stopping,
            lost,
            handle: Some(handle),
        })
    }

    /// Everything the user did since the last call. If the hook thread died,
    /// Esc twice can no longer be seen: report it as pressed (fail-safe).
    pub fn drain(&self) -> Vec<UserEvent> {
        let mut events: Vec<UserEvent> = self.rx.try_iter().collect();
        if self.lost.swap(false, Ordering::SeqCst) {
            events.extend(hooks::hooks_lost(now()));
        }
        events
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        clear_sink();
        hooks::shutdown_monitor(self.handle.take(), &self.stopping, &ACTIVE_LOST, || {
            (self.post_quit)(self.thread)
        });
    }
}
